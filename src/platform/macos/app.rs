//! App orchestration (main thread): menu-bar agent, signal watcher, viewer lifecycle,
//! settings, hotkeys, reconnect.
//!
//! All AppKit callbacks (delegate, controls, menus, timer, views) post a `Cmd` into a
//! thread-local queue that is drained against the single `App` instance. Re-entrant
//! callbacks (AppKit calling back synchronously while a command runs) just queue and are
//! handled right after, so `App` is never borrowed twice. Background threads (permission
//! prompts, screenshot writer) hop to the main queue first.
use super::audio::AudioBridge;
use super::autostart;
use super::capture::{self, Capture, Frame, Permission};
use super::menubar::{self, MenuBar};
use super::render::{self, Gpu, RenderShared, Renderer, Waker};
use super::screenshot;
use super::ui::{Bar, BarState, SettingsPanel, StatsOverlay};
use super::window::ViewerWindow;
use crate::core::clock;
use crate::core::config::{ColorRange, Config, PresentMode, Scaling};
use crate::core::controller::{self, Effects};
use crate::core::hotkeys::HotkeyMap;
use crate::core::modes::{self, DeviceInfo, VideoMode};
use crate::core::signal::{AutoEvent, AutoLauncher, LossReason, SignalDetector, SignalState};
use crate::core::ui_model::{self, LsStatus, RuntimeInfo, UiAction};
use crate::platform::{AudioBackend, CaptureBackend, CaptureSink, Options};
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2::{MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate, NSCursor, NSRunningApplication, NSWindowDelegate};
use objc2_foundation::{NSDistributedNotificationCenter, NSNotification, NSObject, NSRunLoop, NSRunLoopCommonModes, NSString, NSTimer};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

const BUNDLE_ID: &str = "app.zero.viewer";
const OPEN_NOTIFICATION: &str = "app.zero.viewer.open";
const TICK_SECS: f64 = 0.1;

// ---------------------------------------------------------------------------------------------
// Command queue

pub(crate) enum Cmd {
    Start,
    Ui(UiAction),
    Menu(isize),
    Bar(isize),
    Setting(Retained<AnyObject>),
    MouseMoved,
    MouseLeft,
    Resized,
    WindowClosed(usize),
    WindowMoved,
    Tick,
    Permission { video: bool, granted: bool },
    RebuildSettings,
    OpenRequest,
    ShotDone(Result<PathBuf, String>),
    Terminate,
}

/// Commands created on other threads.
enum AsyncCmd {
    Permission { video: bool, granted: bool },
    ShotDone(Result<PathBuf, String>),
}

thread_local! {
    static QUEUE: RefCell<VecDeque<Cmd>> = const { RefCell::new(VecDeque::new()) };
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static LOGIN_LAUNCH: Cell<bool> = const { Cell::new(false) };
}

/// Post a command from the main thread (AppKit callbacks).
pub(crate) fn post(cmd: Cmd) {
    QUEUE.with(|q| q.borrow_mut().push_back(cmd));
    pump();
}

fn post_async(cmd: AsyncCmd) {
    DispatchQueue::main().exec_async(move || {
        post(match cmd {
            AsyncCmd::Permission { video, granted } => Cmd::Permission { video, granted },
            AsyncCmd::ShotDone(r) => Cmd::ShotDone(r),
        })
    });
}

fn pump() {
    APP.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else { return };
        let Some(app) = guard.as_mut() else { return };
        while let Some(cmd) = QUEUE.with(|q| q.borrow_mut().pop_front()) {
            app.handle(cmd);
        }
    });
}

// ---------------------------------------------------------------------------------------------
// Delegate / action target

define_class!(
    // SAFETY: NSObject subclass, main-thread only, no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "ZeroAppDelegate"]
    pub(crate) struct ZeroDelegate;

    impl ZeroDelegate {
        #[unsafe(method(menuAction:))]
        fn menu_action(&self, sender: &AnyObject) {
            let tag: isize = unsafe { msg_send![sender, tag] };
            post(Cmd::Menu(tag));
        }
        #[unsafe(method(barAction:))]
        fn bar_action(&self, sender: &AnyObject) {
            let tag: isize = unsafe { msg_send![sender, tag] };
            post(Cmd::Bar(tag));
        }
        #[unsafe(method(settingAction:))]
        fn setting_action(&self, sender: &AnyObject) {
            post(Cmd::Setting(sender.retain()));
        }
        #[unsafe(method(timerFired:))]
        fn timer_fired(&self, _t: &NSTimer) {
            post(Cmd::Tick);
        }
        #[unsafe(method(openRequest:))]
        fn open_request(&self, _n: &NSNotification) {
            post(Cmd::OpenRequest);
        }
    }

    unsafe impl NSObjectProtocol for ZeroDelegate {}

    unsafe impl NSApplicationDelegate for ZeroDelegate {
        #[unsafe(method(applicationWillFinishLaunching:))]
        fn will_finish_launching(&self, _n: &NSNotification) {
            if autostart::launched_as_login_item() {
                LOGIN_LAUNCH.with(|c| c.set(true));
            }
        }
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, _n: &NSNotification) {
            if autostart::launched_as_login_item() {
                LOGIN_LAUNCH.with(|c| c.set(true));
            }
            post(Cmd::Start);
        }
        #[unsafe(method(applicationShouldTerminateAfterLastWindowClosed:))]
        fn should_terminate_after_last_window(&self, _app: &NSApplication) -> bool {
            false
        }
        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn should_handle_reopen(&self, _app: &NSApplication, _visible: bool) -> bool {
            post(Cmd::OpenRequest);
            true
        }
        #[unsafe(method(applicationWillTerminate:))]
        fn will_terminate(&self, _n: &NSNotification) {
            post(Cmd::Terminate);
        }
    }

    unsafe impl NSWindowDelegate for ZeroDelegate {
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, n: &NSNotification) {
            let p = n.object().map(|o| Retained::as_ptr(&o) as usize).unwrap_or(0);
            post(Cmd::WindowClosed(p));
        }
        #[unsafe(method(windowDidResize:))]
        fn window_did_resize(&self, _n: &NSNotification) {
            post(Cmd::WindowMoved);
        }
        #[unsafe(method(windowDidMove:))]
        fn window_did_move(&self, _n: &NSNotification) {
            post(Cmd::WindowMoved);
        }
    }
);

impl ZeroDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        // SAFETY: NSObject init.
        unsafe { msg_send![super(Self::alloc(mtm).set_ivars(())), init] }
    }
}

// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Purpose {
    /// Cheapest mode, only feeding the signal detector (viewer closed).
    Watch,
    /// The real viewing mode.
    View,
}

struct ActiveCapture {
    cap: Capture,
    device: DeviceInfo,
    mode: VideoMode,
    purpose: Purpose,
}

struct Viewer {
    win: ViewerWindow,
    renderer: Renderer,
    bar: Bar,
    stats: StatsOverlay,
}

struct App {
    mtm: MainThreadMarker,
    opts: Options,
    cfg: Config,
    hk: HotkeyMap,
    rt: RuntimeInfo,
    delegate: Retained<ZeroDelegate>,
    sink: Arc<CaptureSink<Frame>>,
    waker: Arc<Waker>,
    gpu: Option<Arc<Gpu>>,
    capture: Option<ActiveCapture>,
    /// The capture we want running (None = none); retried after failures / unplug.
    want: Option<Purpose>,
    retry_at_ns: u64,
    capture_error: String,
    viewer: Option<Viewer>,
    settings: Option<SettingsPanel>,
    audio: Option<AudioBridge>,
    audio_error: String,
    menubar: Option<MenuBar>,
    auto: AutoLauncher,
    /// The user closed the viewer while the console was on: don't reopen until the signal
    /// has been lost once.
    suppress_auto_open: bool,
    background: bool,
    stopwatch: bool,
    perm_pending: [bool; 2],
    save_at_ns: Option<u64>,
    last_mouse_ns: u64,
    cursor_hidden: bool,
    last_stats_ns: u64,
    started_ns: u64,
    last_soak_log_ns: u64,
    present_since_ns: Option<u64>,
    shot_target: Option<PathBuf>,
    shot_requested_ns: Option<u64>,
    _timer: Option<Retained<NSTimer>>,
}

pub fn run(mtm: MainThreadMarker, opts: Options) -> i32 {
    // Single instance: hand "open" over to the running copy (e.g. the login agent).
    let others = NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(BUNDLE_ID));
    if others.count() > 1 {
        if !opts.background {
            let center = NSDistributedNotificationCenter::defaultCenter();
            // SAFETY: plain notification post without object/userInfo.
            unsafe { center.postNotificationName_object_userInfo_deliverImmediately(&NSString::from_str(OPEN_NOTIFICATION), None, None, true) };
        }
        crate::zlog!("another Zero instance is running; handed over");
        return 0;
    }
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let delegate = ZeroDelegate::new(mtm);
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    let state = App::new(mtm, opts, delegate);
    APP.with(|a| *a.borrow_mut() = Some(state));
    app.run();
    0
}

fn find_device(devs: &[DeviceInfo], cfg: &Config) -> (Option<usize>, bool) {
    if !cfg.device.id.is_empty()
        && let Some(i) = devs.iter().position(|d| d.id == cfg.device.id)
    {
        return (Some(i), false);
    }
    if !cfg.device.name.is_empty() {
        if let Some(i) = devs.iter().position(|d| d.name == cfg.device.name) {
            return (Some(i), false);
        }
        // A remembered device is missing: wait for it rather than jumping to another camera.
        return (None, false);
    }
    (if devs.is_empty() { None } else { Some(0) }, true)
}

impl App {
    fn new(mtm: MainThreadMarker, opts: Options, delegate: Retained<ZeroDelegate>) -> App {
        let cfg = Config::load();
        let now = clock::now_ns();
        let waker = Waker::new();
        let w2 = waker.clone();
        let sink = Arc::new(CaptureSink::new(Box::new(move || w2.wake()), SignalDetector::new(now, &cfg.auto.no_signal_fingerprints)));
        let rt = RuntimeInfo { ls_status: LsStatus::Unsupported, fullscreen: cfg.window.fullscreen, ..RuntimeInfo::default() };
        App {
            mtm,
            hk: HotkeyMap::from_config(&cfg.hotkeys),
            auto: AutoLauncher::new(cfg.auto.enabled, cfg.auto.grace_secs),
            stopwatch: opts.stopwatch,
            shot_target: opts.screenshot_path.as_ref().map(PathBuf::from),
            opts,
            cfg,
            rt,
            delegate,
            sink,
            waker,
            gpu: None,
            capture: None,
            want: None,
            retry_at_ns: 0,
            capture_error: String::new(),
            viewer: None,
            settings: None,
            audio: None,
            audio_error: String::new(),
            menubar: None,
            suppress_auto_open: false,
            background: false,
            perm_pending: [false; 2],
            save_at_ns: None,
            last_mouse_ns: now,
            cursor_hidden: false,
            last_stats_ns: 0,
            started_ns: now,
            last_soak_log_ns: now,
            present_since_ns: None,
            shot_requested_ns: None,
            _timer: None,
        }
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Start => self.start(),
            Cmd::Ui(a) => self.ui(a, false),
            Cmd::Menu(tag) => self.menu(tag),
            Cmd::Bar(tag) => {
                if let Some(b) = self.viewer.as_ref().and_then(|v| v.bar.button(tag)) {
                    self.ui(b.action(), false);
                }
            }
            Cmd::Setting(sender) => {
                let act = self.settings.as_ref().and_then(|s| s.action_for(&sender));
                if let Some((a, slider)) = act {
                    self.ui(a, slider);
                }
            }
            Cmd::MouseMoved => self.mouse_moved(),
            Cmd::MouseLeft => {}
            Cmd::Resized => self.resized(),
            Cmd::WindowClosed(p) => self.window_closed(p),
            Cmd::WindowMoved => self.window_moved(),
            Cmd::Tick => self.tick(),
            Cmd::Permission { video, granted } => self.permission_result(video, granted),
            Cmd::RebuildSettings => self.rebuild_settings(),
            Cmd::OpenRequest => self.open_viewer(),
            Cmd::ShotDone(r) => self.shot_done(r),
            Cmd::Terminate => self.shutdown(),
        }
    }

    // -----------------------------------------------------------------------------------------
    // Startup / shutdown

    fn start(&mut self) {
        let mtm = self.mtm;
        let login = LOGIN_LAUNCH.with(|c| c.get());
        self.background = self.opts.background || login;
        crate::zlog!("Zero (macOS) starting{}", if self.background { " in background" } else { "" });
        self.menubar = Some(MenuBar::new(mtm, &self.delegate));
        // SAFETY: plain timer on the main run loop, added to the common modes so it also fires
        // during menu tracking and live resize.
        unsafe {
            let t =
                NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(TICK_SECS, &self.delegate, sel!(timerFired:), None, true);
            NSRunLoop::currentRunLoop().addTimer_forMode(&t, NSRunLoopCommonModes);
            self._timer = Some(t);
        }
        // SAFETY: observer is the app delegate (lives for the whole run).
        unsafe {
            NSDistributedNotificationCenter::defaultCenter().addObserver_selector_name_object(
                &self.delegate,
                sel!(openRequest:),
                Some(&NSString::from_str(OPEN_NOTIFICATION)),
                None,
            );
        }
        // Keep the login item in sync with the setting when running as an app bundle.
        if NSBundleExt::is_app_bundle()
            && autostart::is_enabled() != self.cfg.auto.start_at_login
            && let Err(e) = autostart::set_enabled(self.cfg.auto.start_at_login)
        {
            crate::zlog!("autostart: {e}");
        }
        self.rt.devices = Capture::list_devices();
        let viewer_now = !self.background || self.shot_target.is_some() || self.opts.soak_secs.is_some();
        if viewer_now {
            self.open_viewer();
        } else {
            self.update_watch();
        }
        self.update_menubar();
    }

    fn shutdown(&mut self) {
        if let Some(mut v) = self.viewer.take() {
            self.remember_window(&v.win);
            v.renderer.stop();
            v.win.close(self.mtm);
        }
        if let Some(mut a) = self.audio.take() {
            a.stop();
        }
        self.stop_capture();
        if let Some(s) = self.settings.take() {
            s.close();
        }
        if let Err(e) = self.cfg.save() {
            crate::zlog!("config save failed: {e}");
        }
    }

    fn quit(&mut self, code: i32) {
        self.shutdown();
        if let Some(m) = self.menubar.take() {
            m.remove();
        }
        if code == 0 && self.opts.soak_secs.is_none() && self.shot_target.is_none() {
            NSApplication::sharedApplication(self.mtm).terminate(None);
        }
        std::process::exit(code);
    }

    // -----------------------------------------------------------------------------------------
    // Capture

    fn stop_capture(&mut self) {
        if let Some(mut a) = self.capture.take() {
            a.cap.stop();
        }
    }

    /// Watch for the signal while the viewer is closed (if auto-launch is on and not paused).
    fn update_watch(&mut self) {
        if self.viewer.is_some() {
            return;
        }
        let want = self.cfg.auto.enabled && !self.auto.paused;
        if want {
            if self.capture.as_ref().map(|c| c.purpose) != Some(Purpose::Watch) {
                self.start_capture(Purpose::Watch);
            }
        } else {
            self.want = None;
            self.stop_capture();
        }
    }

    fn start_capture(&mut self, purpose: Purpose) {
        self.stop_capture();
        self.want = Some(purpose);
        let now = clock::now_ns();
        match capture::permission(true) {
            Permission::Authorized => {}
            Permission::NotDetermined => {
                self.capture_error = "Waiting for camera permission…".into();
                if !self.perm_pending[0] {
                    self.perm_pending[0] = true;
                    capture::request_permission(true, |g| post_async(AsyncCmd::Permission { video: true, granted: g }));
                }
                return;
            }
            Permission::Denied => {
                self.capture_error = "Camera access denied (System Settings › Privacy & Security › Camera)".into();
                self.retry_at_ns = now + 5_000_000_000;
                return;
            }
        }
        self.rt.devices = Capture::list_devices();
        let (idx, auto_picked) = find_device(&self.rt.devices, &self.cfg);
        self.rt.current_device = idx;
        let Some(dev) = idx.map(|i| self.rt.devices[i].clone()) else {
            self.capture_error =
                if self.cfg.device.name.is_empty() { "No capture device".into() } else { format!("Waiting for {}…", self.cfg.device.name) };
            self.retry_at_ns = now + 1_500_000_000;
            return;
        };
        if auto_picked {
            self.cfg.device.id = dev.id.clone();
            self.cfg.device.name = dev.name.clone();
            self.mark_dirty();
        }
        let raw = match Capture::list_modes(&dev) {
            Ok(m) if !m.is_empty() => m,
            Ok(_) => {
                self.capture_error = format!("{} offers no video modes", dev.name);
                self.retry_at_ns = now + 3_000_000_000;
                return;
            }
            Err(e) => {
                self.capture_error = e;
                self.retry_at_ns = now + 2_000_000_000;
                return;
            }
        };
        let mut picker = modes::dedupe(raw.clone());
        modes::sort_for_picker(&mut picker);
        let mode = match purpose {
            Purpose::View => {
                let pref = self.opts.mode.clone().or_else(|| Some(self.cfg.device.mode.clone()).filter(|m| !m.is_empty()));
                match modes::select_mode(&picker, pref.as_deref()) {
                    Some(i) => picker[i].clone(),
                    None => return,
                }
            }
            Purpose::Watch => match modes::select_watch_mode(&raw) {
                Some(i) => raw[i].clone(),
                None => return,
            },
        };
        self.rt.current_mode = if purpose == Purpose::View { picker.iter().position(|m| m.key() == mode.key()) } else { None };
        self.rt.modes = picker;
        self.sink.stats.reset(mode.frame_interval_ns());
        if let Ok(mut s) = self.sink.signal.lock() {
            *s = SignalDetector::new_fresh(now, &self.cfg.auto.no_signal_fingerprints);
        }
        let _ = self.sink.take_events();
        self.sink.mailbox.clear();
        match Capture::open(&dev, &mode, self.sink.clone()) {
            Ok(cap) => {
                self.capture_error.clear();
                self.capture = Some(ActiveCapture { cap, device: dev, mode, purpose });
            }
            Err(e) => {
                crate::zlog!("capture open failed: {e}");
                self.capture_error = e;
                self.retry_at_ns = now + 2_000_000_000;
            }
        }
        if self.settings.is_some() {
            self.schedule_rebuild();
        }
    }

    fn permission_result(&mut self, video: bool, granted: bool) {
        self.perm_pending[if video { 0 } else { 1 }] = false;
        crate::zlog!("{} permission {}", if video { "camera" } else { "microphone" }, if granted { "granted" } else { "denied" });
        if video {
            if let Some(p) = self.want {
                self.start_capture(p);
            }
            if granted && self.viewer.is_some() && self.audio.is_none() {
                self.restart_audio();
            }
        } else if granted && self.viewer.is_some() {
            self.restart_audio();
        }
    }

    // -----------------------------------------------------------------------------------------
    // Audio

    fn restart_audio(&mut self) {
        if let Some(mut a) = self.audio.take() {
            a.stop();
        }
        self.audio_error.clear();
        if !self.cfg.audio.enabled || self.viewer.is_none() {
            return;
        }
        match capture::permission(false) {
            Permission::Authorized => {}
            Permission::NotDetermined => {
                if !self.perm_pending[1] {
                    self.perm_pending[1] = true;
                    capture::request_permission(false, |g| post_async(AsyncCmd::Permission { video: false, granted: g }));
                }
                self.audio_error = "waiting for microphone permission".into();
                return;
            }
            Permission::Denied => {
                self.audio_error = "microphone access denied (System Settings › Privacy & Security › Microphone)".into();
                return;
            }
        }
        let name = self.capture.as_ref().map(|c| c.device.name.clone()).unwrap_or_else(|| self.cfg.device.name.clone());
        match AudioBridge::start(&self.cfg.audio, &name) {
            Ok(a) => self.audio = Some(a),
            Err(e) => {
                crate::zlog!("audio: {e}");
                self.audio_error = e;
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Viewer

    fn open_viewer(&mut self) {
        let mtm = self.mtm;
        if let Some(v) = &self.viewer {
            v.win.show(mtm);
            return;
        }
        if self.gpu.is_none() {
            match Gpu::new() {
                Ok(g) => self.gpu = Some(g),
                Err(e) => {
                    crate::zlog!("Metal init failed: {e}");
                    self.capture_error = format!("Metal init failed: {e}");
                    return;
                }
            }
        }
        let gpu = self.gpu.clone().expect("gpu");
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
        app.setMainMenu(Some(&menubar::main_menu(mtm, &self.delegate)));

        let layer = objc2_quartz_core::CAMetalLayer::new();
        render::configure_layer(&layer, &gpu, self.cfg.video.present);
        let delegate: &ProtocolObject<dyn NSWindowDelegate> = ProtocolObject::from_ref(&*self.delegate);
        let mut win = ViewerWindow::new(mtm, delegate, &self.cfg.window, &self.hk, layer.clone());
        let bar = Bar::new(mtm, &win.root, &self.delegate);
        let mut stats = StatsOverlay::new(mtm, &win.root);
        stats.set_shown(self.cfg.ui.show_stats);
        let (w, h, scale) = win.drawable_metrics();
        render::set_drawable_size(&layer, w, h, scale);
        let shared = RenderShared::new(&self.cfg.video, self.stopwatch);
        let renderer = Renderer::start(gpu, layer, self.sink.clone(), self.waker.clone(), shared);
        win.show(mtm);
        if self.cfg.window.fullscreen {
            win.set_fullscreen(mtm, true);
        }
        self.viewer = Some(Viewer { win, renderer, bar, stats });
        self.resized();
        self.auto.set_viewer_open(true);
        self.rt.fullscreen = self.cfg.window.fullscreen;
        if self.capture.as_ref().map(|c| c.purpose) != Some(Purpose::View) {
            self.start_capture(Purpose::View);
        }
        self.restart_audio();
        self.last_mouse_ns = clock::now_ns();
        if let Some(v) = self.viewer.as_mut() {
            v.bar.set_shown(true);
        }
        self.update_bar();
        self.update_menubar();
    }

    /// `window_closing`: AppKit is already closing the window (red button); only detach.
    fn close_viewer(&mut self, by_user: bool, window_closing: bool) {
        let Some(mut v) = self.viewer.take() else { return };
        self.remember_window(&v.win);
        if let Some(mut a) = self.audio.take() {
            a.stop();
        }
        v.renderer.stop();
        if window_closing {
            v.win.detach(self.mtm);
        } else {
            v.win.close(self.mtm);
        }
        if self.cursor_hidden {
            self.cursor_hidden = false;
        }
        let app = NSApplication::sharedApplication(self.mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        self.auto.set_viewer_open(false);
        if by_user {
            let present = self.sink.signal.lock().map(|s| s.state(clock::now_ns()).0 == SignalState::Present).unwrap_or(false);
            self.suppress_auto_open = present;
        }
        self.stop_capture();
        self.want = None;
        self.update_watch();
        self.mark_dirty();
        self.update_menubar();
    }

    fn remember_window(&mut self, win: &ViewerWindow) {
        let f = win.windowed_frame();
        self.cfg.window.x = f.origin.x.round() as i32;
        self.cfg.window.y = f.origin.y.round() as i32;
        self.cfg.window.width = f.size.width.round() as i32;
        self.cfg.window.height = f.size.height.round() as i32;
    }

    fn window_closed(&mut self, ptr: usize) {
        if let Some(s) = &self.settings
            && Retained::as_ptr(&s.panel) as usize == ptr
        {
            self.settings = None;
            return;
        }
        if let Some(v) = &self.viewer
            && Retained::as_ptr(&v.win.window) as usize == ptr
        {
            self.close_viewer(true, true);
        }
    }

    fn window_moved(&mut self) {
        let Some(v) = &self.viewer else { return };
        if !v.win.is_fullscreen() {
            let f = v.win.windowed_frame();
            self.cfg.window.x = f.origin.x.round() as i32;
            self.cfg.window.y = f.origin.y.round() as i32;
            self.cfg.window.width = f.size.width.round() as i32;
            self.cfg.window.height = f.size.height.round() as i32;
            self.mark_dirty();
        }
    }

    fn resized(&mut self) {
        let Some(v) = &self.viewer else { return };
        let (w, h, scale) = v.win.drawable_metrics();
        render::set_drawable_size(&v.win.layer, w, h, scale);
        v.renderer.request_redraw();
    }

    fn toggle_fullscreen(&mut self) {
        let mtm = self.mtm;
        let Some(v) = self.viewer.as_mut() else { return };
        let on = !v.win.is_fullscreen();
        v.win.set_fullscreen(mtm, on);
        self.cfg.window.fullscreen = on;
        self.rt.fullscreen = on;
        self.mark_dirty();
        self.resized();
        self.update_bar();
    }

    fn mouse_moved(&mut self) {
        self.last_mouse_ns = clock::now_ns();
        self.cursor_hidden = false;
        if let Some(v) = self.viewer.as_mut() {
            v.bar.set_shown(true);
        }
    }

    fn mode_label(&self) -> String {
        match &self.capture {
            Some(c) if c.purpose == Purpose::View => format!("{} · {}", c.device.name, c.mode.label()),
            _ => self.cfg.device.name.clone(),
        }
    }

    fn status_text(&self) -> String {
        if !self.capture_error.is_empty() {
            return self.capture_error.clone();
        }
        self.rt.status.clone()
    }

    fn update_bar(&mut self) {
        let label = {
            let st = self.status_text();
            let m = self.mode_label();
            if st.is_empty() { m } else { format!("{m} — {st}") }
        };
        let (muted, stats, sw) = (self.cfg.audio.muted, self.cfg.ui.show_stats, self.stopwatch);
        if let Some(v) = self.viewer.as_mut() {
            let fs = v.win.is_fullscreen();
            v.bar.update(&BarState { label: &label, muted, stats, stopwatch: sw, fullscreen: fs });
        }
    }

    fn update_menubar(&self) {
        let Some(m) = &self.menubar else { return };
        m.set_paused(self.auto.paused);
        m.set_viewer_open(self.viewer.is_some());
        let st = self.status_text();
        let text = if self.viewer.is_some() {
            "Viewer open".to_string()
        } else if self.capture.as_ref().map(|c| c.purpose) == Some(Purpose::Watch) {
            "Watching for signal…".to_string()
        } else if self.auto.paused {
            "Auto-launch paused".to_string()
        } else if !st.is_empty() {
            st
        } else {
            "Idle".to_string()
        };
        m.set_status(&format!("Zero — {text}"));
    }

    fn stats_text(&self) -> String {
        let s = self.sink.stats.snapshot();
        let present = match self.cfg.video.present {
            PresentMode::Tearing => "Instant",
            PresentMode::Vsync => "VSync",
        };
        let scaling = match self.cfg.video.scaling {
            Scaling::Linear => "Smooth",
            Scaling::Integer => "Integer",
            Scaling::Sharp => "Sharp",
            Scaling::Nearest => "Nearest",
        };
        let range = match self.cfg.video.range {
            ColorRange::Auto => "auto",
            ColorRange::Limited => "limited",
            ColorRange::Full => "full",
        };
        let fmt = self.capture.as_ref().map(|c| capture::fourcc_str(c.cap.delivered)).unwrap_or_default();
        let mut lines = vec![
            format!("{} [{fmt}]", self.mode_label()),
            format!("{present} · {scaling} · range {range} · sharpen {:.2}", self.cfg.video.sharpen),
            format!("in {:.1} fps · out {:.1} fps · dropped {} · late {}", s.fps_in, s.fps_out, s.dropped_total, s.late_total),
            format!("pipe avg {:.2} · p99 {:.2} · max {:.2} ms · upload {:.2} ms", s.pipe_avg_ms, s.pipe_p99_ms, s.pipe_max_ms, s.upload_avg_ms),
            format!(
                "os capture {} · jitter {:.2} ms",
                s.device_age_avg_ms.map(|v| format!("{v:.2} ms")).unwrap_or_else(|| "n/a".into()),
                s.jitter_ms
            ),
        ];
        match &self.audio {
            Some(a) => lines.push(a.latency_info()),
            None if !self.audio_error.is_empty() => lines.push(format!("audio: {}", self.audio_error)),
            None => lines.push("audio off".into()),
        }
        lines.join("\n")
    }

    // -----------------------------------------------------------------------------------------
    // Settings

    fn refresh_runtime(&mut self) {
        self.rt.devices = Capture::list_devices();
        self.rt.current_device = find_device(&self.rt.devices, &self.cfg).0;
        self.rt.audio_inputs = AudioBridge::list_inputs();
        self.rt.audio_outputs = AudioBridge::list_outputs();
        self.rt.test_pattern = self.stopwatch;
        self.rt.fullscreen = self.viewer.as_ref().map(|v| v.win.is_fullscreen()).unwrap_or(self.cfg.window.fullscreen);
        if self.rt.modes.is_empty()
            && let Some(d) = self.rt.current_device.map(|i| self.rt.devices[i].clone())
            && let Ok(raw) = Capture::list_modes(&d)
        {
            let mut p = modes::dedupe(raw);
            modes::sort_for_picker(&mut p);
            self.rt.current_mode = p.iter().position(|m| m.key() == self.cfg.device.mode);
            self.rt.modes = p;
        }
    }

    fn open_settings(&mut self) {
        let mtm = self.mtm;
        self.refresh_runtime();
        if self.settings.is_none() {
            let delegate: &ProtocolObject<dyn NSWindowDelegate> = ProtocolObject::from_ref(&*self.delegate);
            self.settings = Some(SettingsPanel::new(mtm, delegate));
        }
        self.rebuild_settings();
        #[allow(deprecated)] // `activate` needs macOS 14
        NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
        if let Some(s) = &self.settings {
            s.show();
        }
    }

    fn close_settings(&mut self) {
        if let Some(s) = self.settings.take() {
            s.close();
        }
    }

    fn rebuild_settings(&mut self) {
        let sections = ui_model::build_settings(&self.cfg, &self.rt, &self.hk);
        let mtm = self.mtm;
        let target: &AnyObject = &self.delegate;
        if let Some(s) = self.settings.as_mut() {
            s.rebuild(mtm, &sections, target);
        }
    }

    fn schedule_rebuild(&self) {
        // Next run-loop turn: never tear down the control whose action is running.
        DispatchQueue::main().exec_async(|| post(Cmd::RebuildSettings));
    }

    // -----------------------------------------------------------------------------------------
    // Actions

    fn menu(&mut self, tag: isize) {
        match tag {
            menubar::TAG_OPEN => {
                self.suppress_auto_open = false;
                self.open_viewer();
            }
            menubar::TAG_SETTINGS => self.open_settings(),
            menubar::TAG_PAUSE => {
                self.auto.paused = !self.auto.paused;
                self.update_watch();
                self.update_menubar();
            }
            menubar::TAG_QUIT => self.quit(0),
            menubar::TAG_FULLSCREEN => self.ui(UiAction::ToggleFullscreen, false),
            menubar::TAG_CLOSE => self.close_viewer(true, false),
            menubar::TAG_STATS => self.ui(UiAction::ToggleStats, false),
            menubar::TAG_STOPWATCH => self.ui(UiAction::ToggleTestPattern, false),
            menubar::TAG_LOGIN_ITEMS => autostart::open_login_items_settings(),
            _ => {}
        }
    }

    fn ui(&mut self, action: UiAction, from_slider: bool) {
        let structural = matches!(action, UiAction::Set(..) | UiAction::Press(..));
        let fx = controller::apply(&mut self.cfg, &self.rt, &action);
        self.apply_effects(&fx);
        if structural && !from_slider && self.settings.is_some() {
            self.schedule_rebuild();
        }
    }

    fn apply_effects(&mut self, fx: &Effects) {
        if fx.save_config {
            self.mark_dirty();
        }
        if fx.restart_capture {
            self.rt.modes.clear();
            if self.viewer.is_some() {
                self.start_capture(Purpose::View);
            } else {
                self.stop_capture();
                self.update_watch();
            }
        }
        if fx.restart_audio {
            self.restart_audio();
        } else if fx.update_audio
            && let Some(a) = &self.audio
        {
            a.set_volume(self.cfg.audio.volume);
            a.set_muted(self.cfg.audio.muted);
            a.set_delay_ms(self.cfg.audio.av_offset_ms.max(0) as u32);
        }
        if fx.update_render
            && let Some(v) = &self.viewer
        {
            v.renderer.shared.apply(&self.cfg.video);
            render::set_present_mode(&v.win.layer, self.cfg.video.present);
            v.renderer.request_redraw();
        }
        if fx.update_window {
            let top = self.cfg.window.always_on_top;
            if let Some(v) = self.viewer.as_mut() {
                v.win.set_always_on_top(top);
            }
        }
        if fx.update_autostart
            && let Err(e) = autostart::set_enabled(self.cfg.auto.start_at_login)
        {
            crate::zlog!("autostart: {e}");
        }
        if fx.update_auto_launch {
            self.auto.enabled = self.cfg.auto.enabled;
            self.auto.grace_ns = (self.cfg.auto.grace_secs.max(0.0) as f64 * 1e9) as u64;
            self.update_watch();
            self.update_menubar();
        }
        if fx.toggle_fullscreen {
            self.toggle_fullscreen();
        }
        if fx.toggle_stats {
            let on = self.cfg.ui.show_stats;
            let text = self.stats_text();
            if let Some(v) = self.viewer.as_mut() {
                v.stats.set_shown(on);
                if on {
                    v.stats.set_text(&text);
                }
            }
        }
        if fx.toggle_test_pattern {
            self.stopwatch = !self.stopwatch;
            self.rt.test_pattern = self.stopwatch;
            if let Some(v) = &self.viewer {
                v.renderer.shared.stopwatch.store(self.stopwatch, std::sync::atomic::Ordering::Relaxed);
                v.renderer.request_redraw();
            }
        }
        if let Some(open) = fx.toggle_settings {
            if open { self.open_settings() } else { self.close_settings() }
        }
        if fx.screenshot {
            self.request_screenshot();
        }
        if fx.learn_no_signal {
            self.learn_no_signal();
        }
        if fx.open_config_file {
            let _ = self.cfg.save();
            let _ = std::process::Command::new("/usr/bin/open").arg("-t").arg(crate::core::config::config_path()).spawn();
        }
        if fx.quit {
            self.quit(0);
        }
        self.update_bar();
    }

    fn learn_no_signal(&mut self) {
        let Ok(mut s) = self.sink.signal.lock() else { return };
        let Some(p) = s.last_probe() else {
            self.rt.status = "Nothing to learn yet (no frames)".into();
            return;
        };
        let hex = s.learn_no_signal(&p);
        drop(s);
        if !self.cfg.auto.no_signal_fingerprints.contains(&hex) {
            self.cfg.auto.no_signal_fingerprints.push(hex.clone());
            self.mark_dirty();
        }
        crate::zlog!("learned no-signal fingerprint {hex}");
    }

    fn request_screenshot(&mut self) {
        if let Some(v) = &self.viewer {
            v.renderer.shared.request_screenshot();
            v.renderer.request_redraw();
        }
    }

    fn collect_screenshot(&mut self) {
        let frame = self.viewer.as_ref().and_then(|v| v.renderer.shared.shot.lock().ok().and_then(|mut g| g.take()));
        let Some(frame) = frame else { return };
        let full = match self.cfg.video.range {
            ColorRange::Auto => None,
            ColorRange::Limited => Some(false),
            ColorRange::Full => Some(true),
        };
        let path = self.shot_target.clone().unwrap_or_else(screenshot::default_path);
        std::thread::spawn(move || {
            let r = screenshot::save(&frame, full, &path).map(|_| path);
            post_async(AsyncCmd::ShotDone(r));
        });
    }

    fn shot_done(&mut self, r: Result<PathBuf, String>) {
        match &r {
            Ok(p) => crate::zlog!("screenshot saved: {}", p.display()),
            Err(e) => crate::zlog!("screenshot failed: {e}"),
        }
        if self.shot_target.is_some() {
            self.quit(if r.is_ok() { 0 } else { 1 });
        }
    }

    fn mark_dirty(&mut self) {
        if self.save_at_ns.is_none() {
            self.save_at_ns = Some(clock::now_ns() + 1_000_000_000);
        }
    }

    // -----------------------------------------------------------------------------------------
    // Periodic work (10 Hz on the main run loop; never touches the video path)

    fn tick(&mut self) {
        let now = clock::now_ns();

        // Capture health: unplug / runtime error -> reconnect.
        let lost = self.capture.as_ref().map(|c| !c.cap.is_healthy()).unwrap_or(false);
        if lost {
            let busy = self.capture.as_ref().map(|c| c.cap.in_use_elsewhere()).unwrap_or(false);
            crate::zlog!("capture lost{}", if busy { " (device in use by another app)" } else { "" });
            if let Ok(mut s) = self.sink.signal.lock() {
                s.on_device_gone();
            }
            self.stop_capture();
            self.capture_error = if busy { "Capture device in use by another app".into() } else { "Reconnecting…".into() };
            self.retry_at_ns = now + 1_000_000_000;
        }
        for ev in self.sink.take_events() {
            crate::zlog!("capture event: {ev:?}");
        }
        if self.capture.is_none()
            && now >= self.retry_at_ns
            && !self.perm_pending[0]
            && let Some(p) = self.want
        {
            self.start_capture(p);
            if p == Purpose::View && self.capture.is_some() && self.audio.is_none() && self.cfg.audio.enabled {
                self.restart_audio();
            }
        }

        // Signal state -> auto open/close.
        let (state, reason) = if self.capture.is_some() {
            self.sink.signal.lock().map(|s| s.state(now)).unwrap_or((SignalState::Unknown, None))
        } else if self.want.is_some() {
            (SignalState::Lost, Some(LossReason::DeviceGone))
        } else {
            (SignalState::Unknown, None)
        };
        if state == SignalState::Lost {
            self.suppress_auto_open = false;
        }
        let watching_or_viewing = self.capture.is_some() || self.viewer.is_some();
        if watching_or_viewing && !(self.suppress_auto_open && state == SignalState::Present) {
            match self.auto.update(now, state) {
                Some(AutoEvent::OpenViewer) if self.viewer.is_none() => {
                    crate::zlog!("signal detected: opening viewer");
                    self.open_viewer();
                    self.auto.mark_signal_seen();
                }
                Some(AutoEvent::CloseViewer) if self.viewer.is_some() && self.shot_target.is_none() && self.opts.soak_secs.is_none() => {
                    crate::zlog!("signal lost for {:.1} s: closing viewer", self.cfg.auto.grace_secs);
                    self.close_viewer(false, false);
                }
                _ => {}
            }
        }
        self.rt.status = match (state, reason) {
            (SignalState::Lost, Some(LossReason::DeviceGone)) => "Reconnecting…".into(),
            (SignalState::Lost, _) => "No signal".into(),
            _ => String::new(),
        };
        self.present_since_ns = if state == SignalState::Present { Some(self.present_since_ns.unwrap_or(now)) } else { None };

        // Viewer UI: bar auto-hide, cursor auto-hide, stats.
        let autohide = self.cfg.ui.autohide_ms as u64 * 1_000_000;
        let idle = now.saturating_sub(self.last_mouse_ns) > autohide;
        let settings_key = self.settings.as_ref().map(|s| s.panel.isKeyWindow()).unwrap_or(false);
        let stats_due = self.cfg.ui.show_stats && now.saturating_sub(self.last_stats_ns) >= 500_000_000;
        let stats_text = if stats_due { Some(self.stats_text()) } else { None };
        let mut hide_cursor = false;
        if let Some(v) = self.viewer.as_mut() {
            let mouse = v.win.window.mouseLocationOutsideOfEventStream();
            if idle && v.bar.is_shown() && !v.bar.contains(mouse) && !settings_key {
                v.bar.set_shown(false);
            }
            if idle && !self.cursor_hidden && v.win.is_key() && v.win.mouse_inside() && !v.bar.contains(mouse) {
                hide_cursor = true;
            }
            if let Some(t) = &stats_text {
                v.stats.set_text(t);
            }
        }
        if stats_due {
            self.last_stats_ns = now;
        }
        if hide_cursor {
            NSCursor::setHiddenUntilMouseMoves(true);
            self.cursor_hidden = true;
        }
        self.update_bar();
        self.collect_screenshot();

        // --screenshot: first good frame.
        if self.shot_target.is_some() {
            if self.shot_requested_ns.is_none() && self.present_since_ns.map(|t| now - t > 500_000_000).unwrap_or(false) {
                self.shot_requested_ns = Some(now);
                self.request_screenshot();
            }
            if now.saturating_sub(self.started_ns) > 20_000_000_000 && self.shot_requested_ns.is_none() {
                crate::zlog!("screenshot: no signal within 20 s");
                self.quit(1);
            }
        }
        // --soak: periodic stats, timed exit.
        if let Some(secs) = self.opts.soak_secs {
            if now.saturating_sub(self.last_soak_log_ns) >= 10_000_000_000 {
                self.last_soak_log_ns = now;
                crate::zlog!("soak: {}", self.sink.stats.summary_line());
            }
            if now.saturating_sub(self.started_ns) >= secs as u64 * 1_000_000_000 {
                crate::zlog!("soak finished: {}", self.sink.stats.summary_line());
                self.quit(0);
            }
        }

        if let Some(t) = self.save_at_ns
            && now >= t
        {
            self.save_at_ns = None;
            if let Err(e) = self.cfg.save() {
                crate::zlog!("config save failed: {e}");
            }
        }
        self.update_menubar();
    }
}

/// Small helper so `start` reads naturally.
struct NSBundleExt;
impl NSBundleExt {
    fn is_app_bundle() -> bool {
        objc2_foundation::NSBundle::mainBundle().bundlePath().to_string().ends_with(".app")
    }
}
