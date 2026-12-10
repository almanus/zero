//! App orchestration: tray agent + signal watcher + viewer (window, render thread, capture,
//! audio). The main thread owns the window, config and capture sessions and runs a message
//! loop; the render thread owns the D3D11 renderer and the Direct2D UI.
//!
//! ```text
//!  MF callback --put--> Mailbox --take--> render thread: wait_ready, upload, draw, ui, Present
//!       |                                       ^   |
//!       +--wake (SetEvent)----------------------+   +--UiActions--> main thread: controller::apply
//!  window proc --input (channel + wake)-------------^                 -> Effects
//! ```
use super::audio::AudioBridge;
use super::capture::{Capture, Frame};
use super::render::{DXGI_DEVICE_LOST, RenderParams, Renderer, UploadMethod};
use super::screenshot::{self, Image};
use super::tray::{Tray, TrayCommand};
use super::ui::{Ui, UiFrameState};
use super::util::{self, ComGuard, Event};
use super::window::{self, InputEvent, WinEvent, WindowMode};
use super::{autostart, lossless};
use crate::core::clock;
use crate::core::config::{ColorRange, Config, LsMode, PresentMode};
use crate::core::controller::{self, Effects};
use crate::core::hotkeys::{HotkeyMap, Key, Mods};
use crate::core::modes::{self, DeviceInfo, VideoMode};
use crate::core::signal::{AutoEvent, AutoLauncher, LossReason, SignalDetector, SignalState};
use crate::core::stats::{PresentTiming, StatsSnapshot};
use crate::core::ui_model::{self, RuntimeInfo, Section, SettingId, UiAction, Value};
use crate::platform::{AudioBackend, CaptureBackend, CaptureEvent, CaptureSink, Options};
use crate::zlog;
use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, WAIT_OBJECT_0, WPARAM};
use windows::Win32::System::Power::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
use windows::Win32::System::Threading::{CreateMutexW, EVENT_MODIFY_STATE, OpenEventW, SetEvent, THREAD_PRIORITY_HIGHEST};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, PostMessageW, QS_ALLINPUT, TranslateMessage, WM_QUIT,
};
use windows::core::HSTRING;

const INSTANCE_MUTEX: &str = "Local\\Zero.Instance";
const OPEN_EVENT: &str = "Local\\Zero.OpenViewer";

// ------------------------------------------------------------------------------------------
// Render thread protocol
// ------------------------------------------------------------------------------------------

/// Overlay / bar content that changes rarely (sent by the main thread).
#[derive(Clone, Debug, Default)]
pub struct Overlay {
    pub mode_label: String,
    pub status: String,
    pub lines: Vec<String>,
    pub muted: bool,
    pub fullscreen: bool,
    pub show_stats: bool,
    pub stopwatch: bool,
    pub dark: bool,
    pub dpi_scale: f32,
    pub refresh_hz: u32,
}

pub enum RenderCmd {
    Input(InputEvent),
    Resize(u32, u32),
    Redraw,
    Params(RenderParams),
    Sink(Option<Arc<CaptureSink<Frame>>>),
    Sections(Arc<Vec<Section>>),
    Overlay(Box<Overlay>),
    SettingsOpen(bool),
    Toast(String),
    AutohideMs(u32),
    Screenshot,
    Shutdown,
}

pub enum RenderEvent {
    Action(UiAction),
    /// A key the UI did not consume (main thread matches hotkeys).
    Key(Key, Mods),
    Screenshot(Result<Image, String>),
    Fatal(String),
}

/// Coalesced mouse position (a 1000 Hz mouse must not flood the render thread).
#[derive(Default)]
pub struct MouseShared {
    pos: AtomicU64,
    pending: AtomicBool,
}
impl MouseShared {
    fn set(&self, x: f32, y: f32) -> bool {
        self.pos.store(((x.to_bits() as u64) << 32) | y.to_bits() as u64, Ordering::Relaxed);
        !self.pending.swap(true, Ordering::AcqRel)
    }
    fn take(&self) -> Option<(f32, f32)> {
        if self.pending.swap(false, Ordering::AcqRel) {
            let v = self.pos.load(Ordering::Relaxed);
            Some((f32::from_bits((v >> 32) as u32), f32::from_bits(v as u32)))
        } else {
            None
        }
    }
}

struct RenderHandle {
    tx: Sender<RenderCmd>,
    wake: Arc<Event>,
    rx: Receiver<RenderEvent>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl RenderHandle {
    fn send(&self, c: RenderCmd) {
        let _ = self.tx.send(c);
        self.wake.set();
    }
}

struct RenderInit {
    hwnd: isize,
    rx: Receiver<RenderCmd>,
    wake: Arc<Event>,
    out: Sender<RenderEvent>,
    main_wake: Arc<Event>,
    mouse: Arc<MouseShared>,
    cursor_hidden: Arc<AtomicBool>,
    params: RenderParams,
    overlay: Overlay,
    sections: Arc<Vec<Section>>,
    autohide_ms: u32,
    /// Log render-side timing every 10 s (soak runs).
    verbose: bool,
}

fn render_main(mut c: RenderInit) {
    let _com = ComGuard::init_mta();
    util::boost_current_thread("Games", THREAD_PRIORITY_HIGHEST);
    let hwnd = HWND(c.hwnd as *mut _);
    let send = |out: &Sender<RenderEvent>, main_wake: &Event, e: RenderEvent| {
        let _ = out.send(e);
        main_wake.set();
    };
    let mut r = match Renderer::new(Some(hwnd)) {
        Ok(r) => r,
        Err(e) => {
            send(&c.out, &c.main_wake, RenderEvent::Fatal(format!("Direct3D 11 init failed: {}", util::hr_text(&e))));
            return;
        }
    };
    zlog!("render: {} | {} | upload {}", r.adapter_name, r.swap_info(), r.method.name());
    let make_ui = |r: &Renderer, autohide: u32| -> Option<Ui> {
        match Ui::new(&r.device) {
            Ok(mut u) => {
                u.set_autohide_ms(autohide);
                Some(u)
            }
            Err(e) => {
                zlog!("ui: init failed: {e}");
                None
            }
        }
    };
    let mut ui = make_ui(&r, c.autohide_ms);
    if let Some(u) = ui.as_mut() {
        u.set_overlays(c.overlay.show_stats, c.overlay.stopwatch, clock::now_ns());
    }
    // `needs_draw` equivalent without building the frame state first: the UI's own state
    // (bar, sheet, toast, overlays set via set_overlays) plus the overlays we carry.
    let ui_needs = |ui: &Option<Ui>, ov: &Overlay, now: u64| ui.as_ref().is_some_and(|u| ov.show_stats || ov.stopwatch || u.wants_draw(now));
    let mut sink: Option<Arc<CaptureSink<Frame>>> = None;
    let mut settings_open = false;
    let mut need_redraw = true;
    let mut ui_drawn = false;
    let mut last_present = 0u64;
    let mut last_video = 0u64;
    let mut cursor_visible = true;
    let mut pending_resize: Option<(u32, u32)> = None;
    let mut lines: Vec<String> = Vec::new();
    let mut lines_dirty = true;
    let mut lines_at = 0u64;
    let mut upload_ms: Option<f64> = None;
    let mut snap = StatsSnapshot::default();
    let mut snap_at = 0u64;
    let mut last_err_log = 0u64;
    let mut pres_mode = String::new();
    let mut pres_mode_at = 0u64;
    let mut verbose_at = clock::now_ns();
    let (mut v_upload_ns, mut v_present_ns, mut v_frames) = (0u64, 0u64, 0u64);
    let log_err =|last: &mut u64, what: &str| {
        let now = clock::now_ns();
        if now.saturating_sub(*last) > 2_000_000_000 {
            *last = now;
            zlog!("render: {what}");
        }
    };

    loop {
        let now = clock::now_ns();
        let interval = 1_000_000_000 / c.overlay.refresh_hz.max(24) as u64;
        let anim = ui.as_ref().is_some_and(|u| u.is_animating(now)) || c.overlay.stopwatch;
        let stats_idle_refresh = c.overlay.show_stats && now.saturating_sub(last_video) > 250_000_000;
        let timeout_ms = if need_redraw || pending_resize.is_some() {
            0
        } else if (anim || stats_idle_refresh) && !c.params.present_once {
            let due = if stats_idle_refresh && !anim { last_present + 250_000_000 } else { last_present + interval };
            (due.saturating_sub(now) / 1_000_000).clamp(1, 250) as u32
        } else {
            100
        };
        c.wake.wait(timeout_ms);

        let now = clock::now_ns();
        let mut shutdown = false;
        let mut want_screenshot = false;
        while let Ok(cmd) = c.rx.try_recv() {
            match cmd {
                RenderCmd::Input(ev) => {
                    let Some(u) = ui.as_mut() else {
                        if let InputEvent::Key { key, mods, repeat: false } = ev {
                            send(&c.out, &c.main_wake, RenderEvent::Key(key, mods));
                        } else if let InputEvent::DoubleClick { .. } = ev {
                            send(&c.out, &c.main_wake, RenderEvent::Action(UiAction::ToggleFullscreen));
                        }
                        continue;
                    };
                    let action = match ev {
                        InputEvent::Move(x, y) => {
                            u.on_mouse_move(x, y, now);
                            None
                        }
                        InputEvent::Button { x, y, down } => u.on_mouse_button(x, y, down, now),
                        InputEvent::DoubleClick { x, y } => {
                            let a = u.on_mouse_button(x, y, true, now);
                            if a.is_none() && !u.settings_open() { Some(UiAction::ToggleFullscreen) } else { a }
                        }
                        InputEvent::Wheel { x, y, delta } => u.on_mouse_wheel(x, y, delta, now),
                        InputEvent::Key { key, mods, repeat } => {
                            let a = u.on_key(key, mods, now);
                            if a.is_none() && !repeat {
                                send(&c.out, &c.main_wake, RenderEvent::Key(key, mods));
                            }
                            a
                        }
                        InputEvent::Leave => {
                            u.on_mouse_leave(now);
                            None
                        }
                    };
                    if let Some(a) = action {
                        send(&c.out, &c.main_wake, RenderEvent::Action(a));
                    }
                }
                RenderCmd::Resize(w, h) => pending_resize = Some((w, h)),
                RenderCmd::Redraw => need_redraw = true,
                RenderCmd::Params(p) => {
                    c.params = p;
                    lines_dirty = true;
                    need_redraw = true;
                }
                RenderCmd::Sink(s) => sink = s,
                RenderCmd::Sections(s) => {
                    c.sections = s;
                    need_redraw |= settings_open;
                }
                RenderCmd::Overlay(o) => {
                    let toggled = o.show_stats != c.overlay.show_stats || o.stopwatch != c.overlay.stopwatch;
                    c.overlay = *o;
                    lines_dirty = true;
                    if let Some(u) = ui.as_mut() {
                        u.set_overlays(c.overlay.show_stats, c.overlay.stopwatch, now);
                    }
                    need_redraw |= toggled || ui_needs(&ui, &c.overlay, now);
                }
                RenderCmd::SettingsOpen(b) => {
                    settings_open = b;
                    if let Some(u) = ui.as_mut() {
                        u.set_settings_open(b, now);
                    }
                    need_redraw = true;
                }
                RenderCmd::Toast(s) => {
                    if let Some(u) = ui.as_mut() {
                        u.toast(&s, now);
                    }
                    need_redraw = true;
                }
                RenderCmd::AutohideMs(ms) => {
                    if let Some(u) = ui.as_mut() {
                        u.set_autohide_ms(ms);
                    }
                }
                RenderCmd::Screenshot => want_screenshot = true,
                RenderCmd::Shutdown => shutdown = true,
            }
        }
        if shutdown {
            break;
        }
        if let Some((x, y)) = c.mouse.take() {
            if let Some(u) = ui.as_mut() {
                u.on_mouse_move(x, y, now);
            }
        }
        // Live slider values while dragging (e.g. volume) arrive here, not only on release.
        if let Some(a) = ui.as_mut().and_then(|u| u.take_action()) {
            send(&c.out, &c.main_wake, RenderEvent::Action(a));
        }
        if let Some((w, h)) = pending_resize.take() {
            if let Some(u) = ui.as_mut() {
                u.release_targets();
            }
            r.release_back_buffer();
            if let Err(e) = r.resize(w, h) {
                log_err(&mut last_err_log, &format!("ResizeBuffers failed: {}", util::hr_text(&e)));
            }
            lines_dirty = true;
            need_redraw = true;
        }
        let cv = ui.as_ref().is_none_or(|u| u.cursor_visible(now));
        if cv != cursor_visible {
            cursor_visible = cv;
            c.cursor_hidden.store(!cv, Ordering::Relaxed);
            unsafe {
                let _ = PostMessageW(Some(hwnd), window::WM_APP_CURSOR, WPARAM(0), LPARAM(0));
            }
        }
        if want_screenshot {
            let res = r.snapshot_bgra(c.params.range).map(|(width, height, bgra)| Image { width, height, bgra }).map_err(|e| util::hr_text(&e));
            send(&c.out, &c.main_wake, RenderEvent::Screenshot(res));
        }

        // ---- decide whether to present ----
        let has_frame = sink.as_ref().is_some_and(|s| s.mailbox.has_frame());
        let ui_wants = ui_needs(&ui, &c.overlay, now);
        let ui_due = !c.params.present_once
            && ((anim && now >= last_present + interval) || ui_wants != ui_drawn || (stats_idle_refresh && ui_wants && now >= last_present + 250_000_000));
        // In "present once" (Lossless Scaling) mode a non-video present would repeat a frame;
        // only allow it before the first video frame or when the target changed.
        let redraw = need_redraw && (!c.params.present_once || !r.has_video() || last_video == 0);
        if !(has_frame || redraw || ui_due) {
            need_redraw = false;
            continue;
        }

        // Wait for a free swap-chain slot first, then take the NEWEST frame.
        r.wait_ready(if c.params.present == PresentMode::Vsync { 50 } else { 20 });
        let frame = sink.as_ref().and_then(|s| s.mailbox.take());
        let mut timing = None;
        let mut used_frame = None;
        if let Some(f) = frame {
            // "Auto" colour range follows the detector (uncontended try_lock, no blocking).
            if let Some(full) = sink.as_ref().and_then(|s| s.signal.try_lock().ok().map(|d| d.full_range_detected())) {
                r.set_auto_full_range(full);
            }
            match r.upload(&f) {
                Ok(dt) => {
                    v_upload_ns += dt;
                    timing = Some(PresentTiming { arrival_ns: f.arrival_ns, upload_done_ns: clock::now_ns(), present_ns: 0, device_age_ns: f.device_age_ns });
                }
                Err(e) => log_err(&mut last_err_log, &format!("upload failed: {}", util::hr_text(&e))),
            }
            // Released after Present: the last Release returns the sample to the capture pool,
            // which may call into the driver; keep that off the path to the screen.
            used_frame = Some(f);
        }
        let video_rect = match r.draw_frame(&c.params) {
            Ok(v) => v,
            Err(e) => {
                log_err(&mut last_err_log, &format!("draw failed: {}", util::hr_text(&e)));
                [0.0; 4]
            }
        };
        let now2 = clock::now_ns();
        let ui_wants = ui_needs(&ui, &c.overlay, now2);
        if ui_wants {
            if c.overlay.show_stats && now2.saturating_sub(snap_at) > 250_000_000 {
                if let Some(s) = sink.as_ref() {
                    snap = s.stats.snapshot();
                }
                snap_at = now2;
            }
            if lines_dirty || now2.saturating_sub(lines_at) > 1_000_000_000 {
                if let Some(v) = r.take_upload_avg_ms() {
                    upload_ms = Some(v);
                }
                lines.clear();
                lines.extend(c.overlay.lines.iter().cloned());
                lines.push(match c.params.present {
                    PresentMode::Tearing => "Present: Instant (tearing) - Present(0, ALLOW_TEARING) on frame arrival".into(),
                    PresentMode::Vsync => "Present: VSync - wait on waitable object, Present(1, 0)".into(),
                });
                lines.push(r.swap_info());
                lines.push(format!(
                    "Colour range: {}",
                    match c.params.range {
                        ColorRange::Auto => if r.auto_full_range() { "auto -> full (detected)" } else { "auto -> limited" },
                        ColorRange::Limited => "limited (16-235)",
                        ColorRange::Full => "full (0-255)",
                    }
                ));
                lines.push(format!("Presentation: {pres_mode}"));
                lines.push(format!(
                    "Upload: {} {}",
                    r.method.name(),
                    upload_ms.map(|v| format!("{v:.2} ms CPU")).unwrap_or_default()
                ));
                lines.push(format!("GPU: {}", r.adapter_name));
                lines_at = now2;
                lines_dirty = false;
            }
            if let (Some(u), Some(sw)) = (ui.as_mut(), r.swap.as_ref()) {
                let st = UiFrameState {
                    now_ns: now2,
                    sections: &c.sections,
                    stats: if c.overlay.show_stats { Some(&snap) } else { None },
                    stats_lines: &lines,
                    mode_label: &c.overlay.mode_label,
                    status: &c.overlay.status,
                    muted: c.overlay.muted,
                    fullscreen: c.overlay.fullscreen,
                    stopwatch: c.overlay.stopwatch,
                    video_rect,
                    dpi_scale: c.overlay.dpi_scale,
                    dark: c.overlay.dark,
                };
                if let Err(e) = u.draw(&sw.sc, &st) {
                    log_err(&mut last_err_log, &format!("ui draw failed: {e}"));
                }
            }
        }
        ui_drawn = ui_wants;
        let t_present = clock::now_ns();
        let hr = r.present(c.params.present);
        let tp = clock::now_ns();
        drop(used_frame);
        last_present = tp;
        if c.verbose && timing.is_some() {
            v_present_ns += tp - t_present;
            v_frames += 1;
            if tp.saturating_sub(verbose_at) >= 10_000_000_000 {
                zlog!(
                    "render: {} frames, upload {} {:.3} ms CPU avg, Present() call {:.3} ms avg, presentation: {}",
                    v_frames,
                    r.method.name(),
                    v_upload_ns as f64 / v_frames as f64 / 1e6,
                    v_present_ns as f64 / v_frames as f64 / 1e6,
                    pres_mode
                );
                (v_upload_ns, v_present_ns, v_frames, verbose_at) = (0, 0, 0, tp);
            }
        }
        need_redraw = false;
        if DXGI_DEVICE_LOST.contains(&hr.0) {
            zlog!("render: device lost ({:#x}), recreating", hr.0 as u32);
            if let Some(u) = ui.as_mut() {
                u.release_targets(); // before the swap chain goes away
            }
            drop(ui.take());
            drop(r);
            match Renderer::new(Some(hwnd)) {
                Ok(nr) => {
                    r = nr;
                    ui = make_ui(&r, c.autohide_ms);
                    if let Some(u) = ui.as_mut() {
                        u.set_settings_open(settings_open, tp);
                        u.set_overlays(c.overlay.show_stats, c.overlay.stopwatch, tp);
                    }
                    need_redraw = true;
                    continue;
                }
                Err(e) => {
                    send(&c.out, &c.main_wake, RenderEvent::Fatal(format!("Direct3D device lost and could not be recreated: {}", util::hr_text(&e))));
                    return;
                }
            }
        } else if hr.is_err() {
            log_err(&mut last_err_log, &format!("Present failed: {:#x}", hr.0 as u32));
        }
        if let Some(mut t) = timing {
            t.present_ns = tp;
            last_video = tp;
            if let Some(s) = sink.as_ref() {
                s.stats.on_present(t);
            }
        }
        // Once a second (not per frame): how DWM presents us (independent flip vs composed).
        if tp.saturating_sub(pres_mode_at) > 1_000_000_000 {
            pres_mode_at = tp;
            let m = r.presentation_mode();
            if m != pres_mode {
                zlog!("render: presentation mode: {m} ({}x{})", r.target_size().0, r.target_size().1);
                pres_mode = m;
                lines_dirty = true;
            }
        }
    }
    if let Some(u) = ui.as_mut() {
        u.release_targets();
    }
    drop(ui);
    drop(r);
}

// ------------------------------------------------------------------------------------------
// The capture session (one per app, shared by watcher and viewer)
// ------------------------------------------------------------------------------------------

/// What the open device is used for. Switching role changes the media type IN PLACE on the
/// running source reader: the device is never closed/reopened for it (every close/open can
/// show Windows' "camera off / camera on" notification).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Viewer,
    Watch,
}

/// The app's single capture session. Opening runs on a worker thread (activation ~100 ms, and
/// `Capture::open_with` waits up to 1.5 s for a first frame), so the UI never blocks on it.
struct Session {
    cap: Option<Capture>,
    sink: Arc<CaptureSink<Frame>>,
    error: String,
    pending: Option<Receiver<OpenResult>>,
    retry_at: Option<u64>,
    /// Reopen backoff after a real failure: 1, 2, 4, 8, 10 s (reset after a successful open).
    backoff_ms: u64,
    /// Developer synthetic source (ZERO_FAKE_SOURCE) instead of a device (viewer only).
    fake: Option<super::fake::FakeSource>,
}

impl Session {
    fn new() -> Session {
        Session {
            cap: None,
            sink: Arc::new(CaptureSink::new(Box::new(|| {}), SignalDetector::new(0, &[]))),
            error: String::new(),
            pending: None,
            retry_at: None,
            backoff_ms: 1000,
            fake: None,
        }
    }
    fn is_open(&self) -> bool {
        self.cap.is_some() || self.fake.is_some()
    }
    fn close(&mut self) {
        self.pending = None; // a late result is dropped (and its capture stopped) by the worker's failed send
        self.fake = None;
        if let Some(mut c) = self.cap.take() {
            c.stop();
        }
    }
    /// Schedule a reopen after a failure with exponential backoff.
    fn fail(&mut self, now: u64, msg: String) {
        self.close();
        let not_connected = msg.starts_with("No capture device connected");
        // The card just reappeared (the previous failure was "not connected"): right after USB
        // enumeration it often refuses to stream for a moment. Retry fast instead of using the
        // backoff that grew while it was unplugged (measured: 10 s extra wait otherwise).
        if self.error.starts_with("No capture device connected") && !not_connected {
            self.backoff_ms = 1000;
        }
        // While the card is unplugged, look for it every second: that is only a device list
        // (no device open, no camera toast), so the reconnect happens ~1 s after replugging.
        let wait_ms = if not_connected { 1000 } else { self.backoff_ms };
        if !(not_connected && self.error == msg) {
            zlog!("capture: {msg} - retrying in {:.0} s", wait_ms as f64 / 1000.0);
        }
        self.error = msg;
        self.retry_at = Some(now + wait_ms * 1_000_000);
        if !not_connected {
            self.backoff_ms = (self.backoff_ms * 2).min(10_000);
        }
    }
    fn device_name(&self) -> Option<String> {
        self.cap.as_ref().map(|c| c.device().name.clone()).or_else(|| self.fake.as_ref().map(|_| "Synthetic source".to_string()))
    }
    fn mode(&self) -> Option<VideoMode> {
        self.cap.as_ref().map(|c| c.mode().clone()).or_else(|| self.fake.as_ref().map(|_| super::fake::mode()))
    }
}

struct OpenRequest {
    device_cfg: crate::core::config::DeviceCfg,
    role: Role,
    preferred: Option<String>,
    force_watch_mode: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LearnPhase {
    /// Collect fingerprints in the viewer's own mode.
    Viewer,
    /// Then in the watcher's (cheap) mode, which scales the card's screen differently.
    Watch,
}

/// "Learn no-signal screen": the card's idle screen may blink and is fingerprinted per mode,
/// so collect every non-uniform fingerprint for a few seconds in both modes (switched in place).
struct LearnJob {
    phase: LearnPhase,
    until: u64,
    prints: Vec<String>,
}

struct OpenResult {
    devices: Vec<DeviceInfo>,
    cap: Result<Capture, String>,
}

/// Mode policy shared by the open worker and in-place switches.
fn target_mode(native: &[VideoMode], role: Role, preferred: Option<&str>, force_watch: bool) -> Option<VideoMode> {
    let idx = match role {
        Role::Viewer if !force_watch => {
            let key = preferred.and_then(|k| native.iter().find(|m| m.key().eq_ignore_ascii_case(k)).map(|m| m.key()));
            modes::select_mode(native, key.as_deref())
        }
        _ => modes::select_watch_mode(native),
    };
    idx.map(|i| native[i].clone())
}

fn open_worker(req: OpenRequest, sink: Arc<CaptureSink<Frame>>) -> OpenResult {
    let _com = ComGuard::init_mta();
    let devices = Capture::list_devices(); // enumeration only, does not open the device
    let Some(dev) = super::pick_device(&devices, &req.device_cfg) else {
        return OpenResult { devices, cap: Err("No capture device connected".into()) };
    };
    let cap = Capture::open_with(&dev, sink, &|native: &[VideoMode]| {
        let m = target_mode(native, req.role, req.preferred.as_deref(), req.force_watch_mode).ok_or("device reports no modes")?;
        Ok(native.iter().position(|n| n.key() == m.key()).unwrap_or(0))
    });
    OpenResult { devices, cap }
}

// ------------------------------------------------------------------------------------------
// Viewer
// ------------------------------------------------------------------------------------------

struct Viewer {
    hwnd: HWND,
    render: RenderHandle,
    audio: Option<AudioBridge>,
    audio_status: String,
    fullscreen: bool,
    mode: WindowMode,
    _timer: util::TimerResolution,
    overlay: Overlay,
    last_poll: u64,
    last_lines: u64,
    last_ls: u64,
    last_soak: u64,
    started: u64,
    settings_open: bool,
    /// Test hook (ZERO_TEST_MODE_SWITCH=KEY): apply a Settings mode change at this time.
    test_mode_switch: Option<(u64, String)>,
}

struct Watcher {
    last_poll: u64,
}

enum AppMsg {
    Tray(TrayCommand),
    ScreenshotSaved(Result<std::path::PathBuf, String>),
}

struct Instance {
    mutex: HANDLE,
    open_evt: Event,
}
impl Drop for Instance {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.mutex);
        }
    }
}

/// Returns None if another instance runs (after asking it to open its viewer).
fn single_instance(opts: &Options) -> Option<Instance> {
    unsafe {
        let m = CreateMutexW(None, true, &HSTRING::from(INSTANCE_MUTEX)).ok()?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(m);
            if !opts.background {
                if let Ok(e) = OpenEventW(EVENT_MODIFY_STATE, false, &HSTRING::from(OPEN_EVENT)) {
                    let _ = SetEvent(e);
                    let _ = CloseHandle(e);
                }
                println!("Zero is already running: asked it to open the viewer.");
            }
            return None;
        }
        let open_evt = Event::new_named(OPEN_EVENT)?;
        Some(Instance { mutex: m, open_evt })
    }
}

struct App {
    opts: Options,
    cfg: Config,
    hotkeys: HotkeyMap,
    rt: RuntimeInfo,
    launcher: AutoLauncher,
    app_wake: Arc<Event>,
    /// Frame/command wake of the render thread. App-lifetime so the capture sink (which
    /// outlives viewers) can always signal it.
    render_wake: Arc<Event>,
    app_tx: Sender<AppMsg>,
    app_rx: Receiver<AppMsg>,
    tray: Option<Tray>,
    tray_mode: bool,
    instance: Option<Instance>,
    viewer: Option<Viewer>,
    watcher: Option<Watcher>,
    session: Session,
    sections: Arc<Vec<Section>>,
    sections_dirty: bool,
    suppress_auto_open: bool,
    suppress_since: u64,
    /// Wall-clock time of the previous tick (detects resume from sleep).
    last_wall: Option<std::time::SystemTime>,
    learn: Option<LearnJob>,
    quit: bool,
    exit_code: i32,
}

pub fn run(opts: Options) -> i32 {
    let _com = ComGuard::init_mta();
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let test_mode = opts.soak_secs.is_some();
    let instance = if test_mode {
        None
    } else {
        match single_instance(&opts) {
            Some(i) => Some(i),
            None => return 0,
        }
    };
    let cfg = Config::load();
    let (app_tx, app_rx) = channel();
    let mut rt = RuntimeInfo { ls_status: lossless::status(), test_pattern: opts.stopwatch, ..Default::default() };
    rt.audio_inputs = AudioBridge::list_inputs();
    rt.audio_outputs = AudioBridge::list_outputs();
    let mut app = App {
        hotkeys: HotkeyMap::from_config(&cfg.hotkeys),
        launcher: AutoLauncher::new(cfg.auto.enabled, cfg.auto.grace_secs),
        rt,
        app_wake: Arc::new(Event::new_auto()),
        render_wake: Arc::new(Event::new_auto()),
        app_tx,
        app_rx,
        tray: None,
        tray_mode: !test_mode,
        instance,
        viewer: None,
        watcher: None,
        session: Session::new(),
        sections: Arc::new(Vec::new()),
        sections_dirty: true,
        suppress_auto_open: false,
        suppress_since: 0,
        last_wall: None,
        learn: None,
        quit: false,
        exit_code: 0,
        cfg,
        opts,
    };
    let code = app.main_loop();
    let (o, c) = super::capture::device_counts();
    zlog!("app: device opens {o}, closes {c} this run");
    code
}

impl App {
    fn main_loop(&mut self) -> i32 {
        if self.tray_mode {
            self.start_tray();
            // Only touch the Run key when it is wrong; never undo a "disabled" choice made in
            // Task Manager's Startup apps (only the settings toggle does that).
            let want = self.cfg.auto.start_at_login;
            // A ZERO_CONFIG_DIR override (tests, portable setups) must not touch the global Run
            // key: the entry it would write could not even find that config at login.
            let portable = std::env::var_os("ZERO_CONFIG_DIR").is_some();
            let registered = autostart::registered_command();
            // Also migrate a legacy Run entry (delayed ~2 min by Windows) to the logon task.
            let needs = !portable && if want {
                (registered != autostart::command_line().ok() || autostart::legacy_run_entry()) && !autostart::disabled_in_task_manager()
            } else {
                registered.is_some()
            };
            if needs {
                if let Err(e) = autostart::set_enabled(want) {
                    zlog!("autostart: {e}");
                }
            }
        }
        if self.opts.background {
            zlog!("app: background agent started (watching for signal)");
            self.start_watcher();
        } else {
            self.open_viewer(false);
        }
        while !self.quit {
            let timeout = if self.viewer.is_some() {
                50
            } else if self.watcher.is_some() {
                250
            } else {
                1000
            };
            let mut handles = vec![self.app_wake.handle()];
            if let Some(i) = &self.instance {
                handles.push(i.open_evt.handle());
            }
            let r = unsafe { MsgWaitForMultipleObjectsEx(Some(&handles), timeout, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
            let open_requested = handles.len() > 1 && r.0 == WAIT_OBJECT_0.0 + 1;
            self.pump_messages();
            self.handle_window_events();
            if open_requested {
                zlog!("app: open requested by a second launch");
                self.open_viewer(false);
            }
            self.handle_app_msgs();
            self.handle_render_events();
            self.tick();
        }
        self.shutdown();
        self.exit_code
    }

    fn pump_messages(&mut self) {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    self.quit = true;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    fn shutdown(&mut self) {
        self.close_viewer(false);
        self.watcher = None;
        self.session.close();
        self.tray = None;
        let _ = self.cfg.save();
        zlog!("app: exit");
    }

    fn start_tray(&mut self) {
        let tx = self.app_tx.clone();
        let w = self.app_wake.clone();
        let tx = Mutex::new(tx);
        match Tray::spawn(Box::new(move |c| {
            if let Ok(t) = tx.lock() {
                let _ = t.send(AppMsg::Tray(c));
            }
            w.set();
        })) {
            Ok(t) => {
                t.set_paused(self.launcher.paused);
                self.tray = Some(t);
            }
            Err(e) => zlog!("tray: {e}"),
        }
        self.update_tray_tooltip();
    }

    fn update_tray_tooltip(&self) {
        if let Some(t) = &self.tray {
            let s = if self.viewer.is_some() {
                "Zero - viewer open"
            } else if self.launcher.paused {
                "Zero - auto-launch paused"
            } else if self.watcher.is_some() {
                "Zero - watching for signal"
            } else {
                "Zero"
            };
            t.set_tooltip(s);
        }
    }

    // ---------------- capture session ----------------

    /// The role the device should currently serve (None = device closed).
    fn wanted_role(&self) -> Option<Role> {
        if self.viewer.is_some() {
            Some(Role::Viewer)
        } else if self.watcher.is_some() {
            Some(Role::Watch)
        } else {
            None
        }
    }

    fn preferred_key(&self) -> Option<String> {
        self.opts.mode.clone().or_else(|| (!self.cfg.device.mode.is_empty()).then(|| self.cfg.device.mode.clone()))
    }

    fn learn_watch_phase(&self) -> bool {
        self.learn.as_ref().is_some_and(|l| l.phase == LearnPhase::Watch)
    }

    /// Sink for a fresh device open: its detector ignores the card's power-up picture.
    fn new_sink(&self) -> Arc<CaptureSink<Frame>> {
        let w = self.render_wake.clone();
        Arc::new(CaptureSink::new(Box::new(move || w.set()), SignalDetector::new_fresh(clock::now_ns(), &self.cfg.auto.no_signal_fingerprints)))
    }

    /// Start opening the device on a worker thread.
    fn begin_open(&mut self, role: Role) {
        let sink = self.new_sink();
        self.session.sink = sink.clone();
        self.session.retry_at = None;
        if let Some(v) = &self.viewer {
            v.render.send(RenderCmd::Sink(Some(sink.clone())));
        }
        if role == Role::Viewer && super::fake::enabled() {
            zlog!("capture: ZERO_FAKE_SOURCE set, using the synthetic 1080p60 YUY2 source");
            self.session.fake = Some(super::fake::FakeSource::start(sink));
            return;
        }
        let req = OpenRequest { device_cfg: self.cfg.device.clone(), role, preferred: self.preferred_key(), force_watch_mode: self.learn_watch_phase() };
        let (tx, rx) = channel();
        let wake = self.app_wake.clone();
        let _ = std::thread::Builder::new().name("zero-open".into()).spawn(move || {
            let r = open_worker(req, sink);
            // If the session was abandoned meanwhile, the send fails and the capture is dropped (stopped) here.
            let _ = tx.send(r);
            wake.set();
        });
        self.session.pending = Some(rx);
    }

    /// Bring the device in line with the wanted role. Never closes/reopens the device for a
    /// role change: an open device is switched in place. Opens only when nothing is open,
    /// closes only when nothing needs it.
    fn sync_capture(&mut self, now: u64) {
        let Some(role) = self.wanted_role() else {
            if self.session.is_open() || self.session.pending.is_some() {
                self.session.close();
            }
            self.session.retry_at = None;
            return;
        };
        if self.session.fake.is_some() {
            if role != Role::Viewer {
                self.session.close();
            }
            return;
        }
        if self.session.pending.is_some() {
            return; // poll_open re-syncs when the open completes
        }
        let preferred = self.preferred_key();
        let force_watch = self.learn_watch_phase();
        let fingerprints = self.cfg.auto.no_signal_fingerprints.clone();
        if let Some(cap) = self.session.cap.as_mut() {
            let Some(target) = target_mode(cap.native_modes(), role, preferred.as_deref(), force_watch) else { return };
            if target.key() == cap.mode().key() {
                return;
            }
            match cap.set_mode(&target) {
                Ok(()) => {
                    if let Ok(mut d) = self.session.sink.signal.lock() {
                        *d = SignalDetector::new(now, &fingerprints);
                    }
                    self.on_capture_changed();
                }
                Err(e) => {
                    // Only MJPEG on an uncompressed reader (or a driver refusing the switch)
                    // lands here: reopen once, immediately.
                    zlog!("capture: in-place switch to {} failed ({e}), reopening", target.key());
                    self.session.close();
                    self.begin_open(role);
                }
            }
            return;
        }
        if self.session.retry_at.is_none_or(|t| now >= t) {
            self.begin_open(role);
        }
    }

    /// Collect a finished open.
    fn poll_open(&mut self, now: u64) {
        let Some(rx) = self.session.pending.as_ref() else { return };
        let res = match rx.try_recv() {
            Ok(r) => r,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(_) => OpenResult { devices: vec![], cap: Err("capture open thread died".into()) },
        };
        self.session.pending = None;
        self.rt.devices = res.devices;
        match res.cap {
            Ok(c) => {
                self.session.cap = Some(c);
                self.session.error.clear();
                self.session.retry_at = None;
                self.session.backoff_ms = 1000;
                let dev = self.session.cap.as_ref().unwrap().device().clone();
                if self.cfg.device.id != dev.id {
                    self.cfg.device.id = dev.id.clone();
                    self.cfg.device.name = dev.name.clone();
                    let _ = self.cfg.save();
                }
                // The role may have changed while opening: switch in place if needed.
                self.sync_capture(now);
                self.on_capture_changed();
            }
            Err(e) => self.session.fail(now, e),
        }
    }

    /// The open device or its mode changed: refresh runtime info, window, audio, overlay.
    fn on_capture_changed(&mut self) {
        if let Some(c) = &self.session.cap {
            let mut picker = modes::dedupe(c.native_modes().to_vec());
            modes::sort_for_picker(&mut picker);
            let key = c.mode().key();
            self.rt.current_mode = picker.iter().position(|m| m.key() == key);
            self.rt.modes = picker;
            let id = c.device().id.clone();
            self.rt.current_device = self.rt.devices.iter().position(|d| d.id == id);
        }
        if self.viewer.is_some() {
            let v = self.viewer.as_ref().unwrap();
            let need_audio = v.audio.is_none() && self.session.is_open();
            let relayout = matches!(v.mode, WindowMode::Native(..)) || (v.fullscreen && self.cfg.lossless.mode != LsMode::Off);
            if need_audio {
                self.start_audio();
            }
            if relayout {
                self.apply_window_mode(true);
            }
            self.push_overlay();
        }
        self.sections_dirty = true;
    }

    /// Settings changed device or mode. Same device: in-place switch. Other device: reopen
    /// (user initiated, so one camera notification is expected).
    fn restart_capture(&mut self) {
        let other_device = self.session.cap.as_ref().is_some_and(|c| !c.device().id.eq_ignore_ascii_case(&self.cfg.device.id));
        if other_device || !self.session.is_open() {
            self.session.close();
            self.session.retry_at = None;
            self.session.backoff_ms = 1000;
        }
        self.sync_capture(clock::now_ns());
        self.push_overlay();
    }

    // ---------------- watcher ----------------

    fn start_watcher(&mut self) {
        if self.watcher.is_some() || self.viewer.is_some() || !self.tray_mode {
            return;
        }
        if !self.cfg.auto.enabled || self.launcher.paused {
            self.update_tray_tooltip();
            self.sync_capture(clock::now_ns()); // nothing watches: close the device
            return;
        }
        self.launcher.set_viewer_open(false);
        self.watcher = Some(Watcher { last_poll: 0 });
        self.sync_capture(clock::now_ns());
        self.update_tray_tooltip();
    }

    fn stop_watcher(&mut self) {
        if self.watcher.take().is_some() {
            self.sync_capture(clock::now_ns());
        }
    }

    fn tick_watcher(&mut self, now: u64) {
        let Some(w) = self.watcher.as_mut() else { return };
        if now.saturating_sub(w.last_poll) < 250_000_000 || !self.session.is_open() {
            return;
        }
        w.last_poll = now;
        // "No signal" (stall, uniform or a learned no-signal screen) is never a reason to
        // reopen the device: the open stream simply resumes delivering when HDMI comes back.
        let state = self.session.sink.signal.lock().map(|d| d.state(now).0).unwrap_or(SignalState::Unknown);
        // Diagnostics: trace what the detector sees during a fresh open's settle window (where
        // a card's power-up picture lives). A few lines per device open, never during play.
        if let Ok(d) = self.session.sink.signal.lock() {
            let age = d.age_ns(now);
            if d.settle_ns > 2_000_000_000 && age < d.settle_ns + 4_000_000_000 {
                if let Some(p) = d.last_probe() {
                    zlog!("trace: +{:.2}s {:?} mean {:.1} sd {:.1} changing {}", age as f64 / 1e9, state, p.mean, p.stddev, d.is_changing(now));
                }
            }
        }
        // The suppression ends when the console goes off (Lost) or after 15 minutes.
        if self.suppress_auto_open && (state == SignalState::Lost || now.saturating_sub(self.suppress_since) > 15 * 60 * 1_000_000_000) {
            self.suppress_auto_open = false;
        }
        if let Some(AutoEvent::OpenViewer) = self.launcher.update(now, state) {
            if !self.suppress_auto_open {
                let why = self.session.sink.signal.lock().ok().and_then(|d| d.last_probe().map(|p| (d.age_ns(now), d.is_changing(now), p.stddev)));
                if let Some((age, changing, sd)) = why {
                    zlog!("watcher: signal present ({}, sd {:.1}, stream age {:.1} s) -> opening viewer", if changing { "moving picture" } else { "detailed still picture" }, sd, age as f64 / 1e9);
                } else {
                    zlog!("watcher: signal present -> opening viewer");
                }
                self.open_viewer(true);
            }
        }
    }

    // ---------------- viewer ----------------

    fn render_params(&self) -> RenderParams {
        let policy = controller::ls_window_policy(self.cfg.lossless.mode);
        let native = self.viewer.as_ref().is_some_and(|v| matches!(v.mode, WindowMode::Native(..)));
        RenderParams {
            present: self.cfg.video.present,
            range: self.cfg.video.range,
            scaling: self.cfg.video.scaling,
            sharpen: self.cfg.video.sharpen,
            one_to_one: native,
            present_once: self.cfg.lossless.mode != LsMode::Off && policy.present_once_per_frame,
        }
    }

    fn open_viewer(&mut self, auto: bool) {
        if let Some(v) = &self.viewer {
            window::focus(v.hwnd);
            return;
        }
        let hwnd = match window::create() {
            Ok(h) => h,
            Err(e) => {
                zlog!("viewer: window creation failed: {e}");
                return;
            }
        };
        let (cmd_tx, cmd_rx) = channel::<RenderCmd>();
        let (ev_tx, ev_rx) = channel::<RenderEvent>();
        let render_wake = self.render_wake.clone();
        let mouse = Arc::new(MouseShared::default());
        let cursor_hidden = Arc::new(AtomicBool::new(false));
        {
            let (t1, w1, m1) = (cmd_tx.clone(), render_wake.clone(), mouse.clone());
            let (t2, w2) = (cmd_tx.clone(), render_wake.clone());
            let (t3, w3) = (cmd_tx.clone(), render_wake.clone());
            window::set_link(Some(window::WndLink {
                on_input: Box::new(move |ev| {
                    if let InputEvent::Move(x, y) = ev {
                        if m1.set(x, y) {
                            w1.set();
                        }
                    } else {
                        let _ = t1.send(RenderCmd::Input(ev));
                        w1.set();
                    }
                }),
                on_resize: Box::new(move |w, h| {
                    let _ = t2.send(RenderCmd::Resize(w, h));
                    w2.set();
                }),
                on_redraw: Box::new(move || {
                    let _ = t3.send(RenderCmd::Redraw);
                    w3.set();
                }),
                cursor_hidden: cursor_hidden.clone(),
            }));
        }
        let fullscreen = self.cfg.window.fullscreen;
        let overlay = Overlay {
            muted: self.cfg.audio.muted,
            fullscreen,
            show_stats: self.cfg.ui.show_stats,
            stopwatch: self.rt.test_pattern,
            dark: util::system_dark_mode(),
            dpi_scale: window::dpi_scale(hwnd),
            refresh_hz: window::refresh_hz(hwnd),
            ..Default::default()
        };
        self.viewer = Some(Viewer {
            hwnd,
            render: RenderHandle { tx: cmd_tx, wake: render_wake.clone(), rx: ev_rx, join: None },
            audio: None,
            audio_status: String::new(),
            fullscreen,
            mode: WindowMode::Windowed,
            _timer: util::TimerResolution::one_ms(),
            overlay: overlay.clone(),
            last_poll: 0,
            last_lines: 0,
            last_ls: clock::now_ns(),
            last_soak: clock::now_ns(),
            started: clock::now_ns(),
            settings_open: false,
            test_mode_switch: std::env::var("ZERO_TEST_MODE_SWITCH").ok().map(|k| (clock::now_ns() + 8_000_000_000, k)),
        });
        // Watcher -> viewer: the open device is switched to the viewer's mode in place.
        self.watcher = None;
        self.sync_capture(clock::now_ns());
        self.apply_window_mode(false);
        let params = self.render_params();
        self.rebuild_sections(true);
        let sink = self.session.sink.clone();
        let v = self.viewer.as_mut().unwrap();
        let init = RenderInit {
            hwnd: hwnd.0 as isize,
            rx: cmd_rx,
            wake: render_wake,
            out: ev_tx,
            main_wake: self.app_wake.clone(),
            mouse,
            cursor_hidden,
            params,
            overlay,
            sections: self.sections.clone(),
            autohide_ms: self.cfg.ui.autohide_ms,
            verbose: self.opts.soak_secs.is_some(),
        };
        v.render.join = Some(std::thread::Builder::new().name("zero-render".into()).spawn(move || render_main(init)).expect("spawn render thread"));
        v.render.send(RenderCmd::Sink(Some(sink)));
        window::focus(hwnd);
        unsafe {
            SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
        }
        self.launcher.set_viewer_open(true);
        if auto {
            self.launcher.mark_signal_seen();
        }
        if self.session.is_open() {
            self.on_capture_changed();
        }
        self.push_overlay();
        self.update_tray_tooltip();
        zlog!("viewer: opened ({})", if auto { "auto" } else { "manual" });
        // Test hook: run "Learn no-signal screen" without the UI (used by automated checks).
        if std::env::var_os("ZERO_TEST_LEARN").is_some() {
            self.learn_no_signal();
        }
        if std::env::var_os("ZERO_TEST_SETTINGS").is_some() {
            self.set_settings(true);
        }
    }

    fn close_viewer(&mut self, by_user: bool) {
        let Some(mut v) = self.viewer.take() else { return };
        self.learn = None;
        if let Some(r) = window::windowed_rect(v.hwnd) {
            self.save_rect(r);
        }
        // Respect a manual close unless the console is clearly off (Lost): a static menu or a
        // paused game (Unknown) must not be reopened the moment something moves.
        let signal_lost = self.session.sink.signal.lock().map(|d| d.state(clock::now_ns()).0 == SignalState::Lost).unwrap_or(true);
        v.render.send(RenderCmd::Shutdown);
        if let Some(j) = v.render.join.take() {
            // Pump messages while waiting: DXGI may send messages to the window during teardown.
            let h = HANDLE(j.as_raw_handle());
            let deadline = clock::now_ns() + 3_000_000_000;
            while clock::now_ns() < deadline {
                let r = unsafe { MsgWaitForMultipleObjectsEx(Some(&[h]), 50, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
                if r == WAIT_OBJECT_0 {
                    break;
                }
                self.pump_messages();
            }
            let _ = j.join();
        }
        window::set_link(None);
        if let Some(mut a) = v.audio.take() {
            a.stop();
        }
        window::destroy(v.hwnd);
        let _ = window::take_events();
        unsafe {
            SetThreadExecutionState(ES_CONTINUOUS);
        }
        drop(v);
        self.launcher.set_viewer_open(false);
        if by_user && !signal_lost {
            self.suppress_auto_open = true;
            self.suppress_since = clock::now_ns();
        }
        let _ = self.cfg.save();
        zlog!("viewer: closed{}", if by_user { " by user" } else { "" });
        // Viewer -> watcher switches the device to the watch mode in place; without a
        // watcher (quit, auto-launch off, paused) the device is closed.
        if !self.quit {
            self.start_watcher();
        }
        self.sync_capture(clock::now_ns());
        self.update_tray_tooltip();
    }

    fn save_rect(&mut self, r: windows::Win32::Foundation::RECT) {
        self.cfg.window.x = r.left;
        self.cfg.window.y = r.top;
        self.cfg.window.width = r.right - r.left;
        self.cfg.window.height = r.bottom - r.top;
    }

    fn windowed_rect(&self, hwnd: HWND) -> windows::Win32::Foundation::RECT {
        let w = &self.cfg.window;
        let r = windows::Win32::Foundation::RECT { left: w.x, top: w.y, right: w.x + w.width, bottom: w.y + w.height };
        if w.width > 0 && window::rect_is_visible(&r) { r } else { window::default_windowed_rect(hwnd) }
    }

    /// Apply fullscreen/windowed + Lossless Scaling window policy + always-on-top.
    fn apply_window_mode(&mut self, notify: bool) {
        let policy = controller::ls_window_policy(self.cfg.lossless.mode);
        let ls_native = self.cfg.lossless.mode != LsMode::Off && policy.native_size_window;
        let Some(v) = self.viewer.as_ref() else { return };
        let hwnd = v.hwnd;
        if let Some(r) = window::windowed_rect(hwnd) {
            self.save_rect(r);
        }
        let v = self.viewer.as_ref().unwrap();
        let native_size = self.session.cap.as_ref().map(|c| (c.info().width, c.info().height));
        let mode = match (v.fullscreen, ls_native, native_size) {
            (true, true, Some((w, h))) => WindowMode::Native(w, h),
            (true, _, _) => WindowMode::Fullscreen,
            (false, _, _) => WindowMode::Windowed,
        };
        let rect = self.windowed_rect(hwnd);
        window::apply_mode(hwnd, mode, rect, self.cfg.window.always_on_top);
        let v = self.viewer.as_mut().unwrap();
        v.mode = mode;
        self.rt.fullscreen = v.fullscreen;
        if notify {
            let p = self.render_params();
            let v = self.viewer.as_mut().unwrap();
            v.render.send(RenderCmd::Params(p));
            v.overlay.fullscreen = v.fullscreen;
            self.push_overlay();
            self.sections_dirty = true;
        }
    }

    fn start_audio(&mut self) {
        let name = self.session.device_name().unwrap_or_else(|| self.cfg.device.name.clone());
        let Some(v) = self.viewer.as_mut() else { return };
        if let Some(mut a) = v.audio.take() {
            a.stop();
        }
        if !self.cfg.audio.enabled {
            v.audio_status = "off".into();
            return;
        }
        match AudioBridge::start(&self.cfg.audio, &name) {
            Ok(a) => {
                a.set_volume(self.cfg.audio.volume);
                a.set_muted(self.cfg.audio.muted);
                a.set_delay_ms(self.cfg.audio.av_offset_ms.max(0) as u32);
                v.audio = Some(a);
                v.audio_status.clear();
            }
            Err(e) => {
                if v.audio_status != e {
                    zlog!("audio: {e}");
                }
                v.audio_status = e;
            }
        }
    }

    fn mode_label(&self) -> String {
        match (self.session.device_name(), self.session.mode()) {
            (Some(d), Some(m)) => format!("{d} · {}", m.label()),
            _ if !self.cfg.device.name.is_empty() => self.cfg.device.name.clone(),
            _ => "No capture device".into(),
        }
    }

    fn stats_lines(&self) -> Vec<String> {
        let Some(v) = &self.viewer else { return vec![] };
        let mut l = Vec::new();
        match &self.session.cap {
            Some(c) => {
                let (i, m) = (c.info(), c.mode());
                l.push(format!(
                    "Capture: {} -> {:?} {}x{}{}",
                    m.label(),
                    i.format,
                    i.width,
                    i.height,
                    if c.uses_decoder() { " (MJPEG decoder, adds latency + CPU)" } else { "" }
                ));
                l.push(format!(
                    "Capture path: MF source reader, async, 1 request in flight, low latency, converters {}, timestamps: {}",
                    if c.uses_decoder() { "on" } else { "off" },
                    c.timestamp_source().name()
                ));
            }
            None if self.session.fake.is_some() => l.push("Capture: synthetic 1920x1080 YUY2 60 fps (ZERO_FAKE_SOURCE)".into()),
            None => l.push(format!("Capture: {}", if self.session.error.is_empty() { "not open" } else { &self.session.error })),
        }
        l.push(match &v.audio {
            Some(a) => format!("Audio: {}", a.latency_info()),
            None => format!("Audio: {}", if v.audio_status.is_empty() { "off" } else { &v.audio_status }),
        });
        if self.cfg.lossless.mode != LsMode::Off {
            l.push(format!("Lossless Scaling: {:?} ({:?}), window {:?}", self.cfg.lossless.mode, self.rt.ls_status, v.mode));
        }
        l
    }

    fn push_overlay(&mut self) {
        let label = self.mode_label();
        let lines = self.stats_lines();
        let status = self.rt.status.clone();
        let (muted, show_stats, stopwatch) = (self.cfg.audio.muted, self.cfg.ui.show_stats, self.rt.test_pattern);
        let Some(v) = self.viewer.as_mut() else { return };
        v.overlay.mode_label = label;
        v.overlay.lines = lines;
        v.overlay.status = status;
        v.overlay.muted = muted;
        v.overlay.show_stats = show_stats;
        v.overlay.stopwatch = stopwatch;
        v.overlay.fullscreen = v.fullscreen;
        v.render.send(RenderCmd::Overlay(Box::new(v.overlay.clone())));
    }

    fn rebuild_sections(&mut self, force: bool) {
        if !force && !self.sections_dirty {
            return;
        }
        self.sections_dirty = false;
        let s = ui_model::build_settings(&self.cfg, &self.rt, &self.hotkeys);
        if force || *self.sections != s {
            self.sections = Arc::new(s);
            if let Some(v) = &self.viewer {
                if v.render.join.is_some() {
                    v.render.send(RenderCmd::Sections(self.sections.clone()));
                }
            }
        }
    }

    fn toast(&self, msg: &str) {
        if let Some(v) = &self.viewer {
            v.render.send(RenderCmd::Toast(msg.to_string()));
        }
    }

    // ---------------- events ----------------

    fn handle_window_events(&mut self) {
        for ev in window::take_events() {
            match ev {
                WinEvent::Close => {
                    self.close_viewer(true);
                    if !self.tray_mode {
                        self.quit = true;
                    }
                }
                WinEvent::SaveRect => {
                    if let Some(v) = &self.viewer {
                        if let Some(r) = window::windowed_rect(v.hwnd) {
                            self.save_rect(r);
                            let _ = self.cfg.save();
                        }
                    }
                }
                WinEvent::DisplayChanged => {
                    if let Some(v) = self.viewer.as_mut() {
                        v.overlay.refresh_hz = window::refresh_hz(v.hwnd);
                    }
                    if self.viewer.as_ref().is_some_and(|v| v.mode != WindowMode::Windowed) {
                        self.apply_window_mode(true);
                    }
                }
                WinEvent::DpiChanged(dpi) => {
                    if let Some(v) = self.viewer.as_mut() {
                        v.overlay.dpi_scale = dpi as f32 / 96.0;
                    }
                    self.push_overlay();
                }
            }
        }
    }

    fn handle_app_msgs(&mut self) {
        while let Ok(m) = self.app_rx.try_recv() {
            match m {
                AppMsg::Tray(c) => match c {
                    TrayCommand::Open => self.open_viewer(false),
                    TrayCommand::Settings => {
                        self.open_viewer(false);
                        self.set_settings(true);
                    }
                    TrayCommand::TogglePauseAutoLaunch => {
                        self.launcher.paused = !self.launcher.paused;
                        if let Some(t) = &self.tray {
                            t.set_paused(self.launcher.paused);
                        }
                        if self.launcher.paused {
                            self.stop_watcher();
                        } else {
                            self.start_watcher();
                        }
                        self.update_tray_tooltip();
                    }
                    TrayCommand::Quit => self.quit = true,
                },
                AppMsg::ScreenshotSaved(r) => match r {
                    Ok(p) => {
                        zlog!("screenshot: saved {}", p.display());
                        self.toast("Screenshot saved (and copied)");
                    }
                    Err(e) => {
                        zlog!("screenshot: {e}");
                        self.toast(&format!("Screenshot failed: {e}"));
                    }
                },
            }
        }
    }

    fn handle_render_events(&mut self) {
        let mut evs = Vec::new();
        if let Some(v) = &self.viewer {
            while let Ok(e) = v.render.rx.try_recv() {
                evs.push(e);
            }
        }
        for e in evs {
            match e {
                RenderEvent::Action(a) => self.apply_action(a),
                RenderEvent::Key(k, m) => {
                    if let Some(h) = self.hotkeys.lookup(m, k) {
                        self.apply_action(UiAction::Hotkey(h));
                    }
                }
                RenderEvent::Screenshot(r) => self.on_screenshot(r),
                RenderEvent::Fatal(e) => {
                    zlog!("viewer: {e}");
                    self.close_viewer(false);
                    if !self.tray_mode {
                        self.exit_code = 1;
                        self.quit = true;
                    }
                }
            }
        }
    }

    fn on_screenshot(&mut self, r: Result<Image, String>) {
        let img = match r {
            Ok(i) => i,
            Err(e) => {
                self.toast(&format!("Screenshot failed: {e}"));
                return;
            }
        };
        if let Some(v) = &self.viewer {
            if let Err(e) = screenshot::copy_to_clipboard(&img, v.hwnd) {
                zlog!("screenshot: clipboard: {e}");
            }
        }
        let tx = self.app_tx.clone();
        let wake = self.app_wake.clone();
        let _ = std::thread::Builder::new().name("zero-png".into()).spawn(move || {
            let _com = ComGuard::init_mta();
            let path = screenshot::default_path();
            let r = screenshot::save_png(&img, &path).map(|_| path);
            let _ = tx.send(AppMsg::ScreenshotSaved(r));
            wake.set();
        });
    }

    fn set_settings(&mut self, open: bool) {
        if let Some(v) = self.viewer.as_mut() {
            v.settings_open = open;
            v.render.send(RenderCmd::SettingsOpen(open));
            if open {
                self.rt.audio_inputs = AudioBridge::list_inputs();
                self.rt.audio_outputs = AudioBridge::list_outputs();
                self.rt.devices = Capture::list_devices();
                let id = self.session.cap.as_ref().map(|c| c.device().id.clone());
                self.rt.current_device = id.and_then(|id| self.rt.devices.iter().position(|x| x.id == id));
                self.sections_dirty = true;
            }
        }
    }

    fn apply_action(&mut self, a: UiAction) {
        let fx = controller::apply(&mut self.cfg, &self.rt, &a);
        self.execute(fx);
    }

    fn execute(&mut self, fx: Effects) {
        if fx == Effects::default() {
            return;
        }
        if fx.quit {
            self.quit = true;
            return;
        }
        if fx.restart_capture {
            self.restart_capture();
        }
        if fx.update_auto_launch && self.viewer.is_none() {
            // Auto-launch toggled while only the agent runs: start/stop watching (opens/closes the device).
            if self.cfg.auto.enabled && !self.launcher.paused {
                self.start_watcher();
            } else {
                self.stop_watcher();
            }
        }
        if fx.restart_audio {
            self.start_audio();
        } else if fx.update_audio {
            if let Some(a) = self.viewer.as_ref().and_then(|v| v.audio.as_ref()) {
                a.set_volume(self.cfg.audio.volume);
                a.set_muted(self.cfg.audio.muted);
                a.set_delay_ms(self.cfg.audio.av_offset_ms.max(0) as u32);
            }
        }
        if fx.toggle_fullscreen {
            if let Some(v) = self.viewer.as_mut() {
                v.fullscreen = !v.fullscreen;
                self.cfg.window.fullscreen = v.fullscreen;
                let _ = self.cfg.save();
            }
            self.apply_window_mode(true);
        } else if fx.update_window {
            self.apply_window_mode(true);
        }
        if fx.update_render {
            let p = self.render_params();
            if let Some(v) = &self.viewer {
                v.render.send(RenderCmd::Params(p));
            }
        }
        if fx.update_autostart {
            if let Err(e) = autostart::set_enabled(self.cfg.auto.start_at_login) {
                self.toast(&format!("Start at login: {e}"));
            }
        }
        if fx.update_auto_launch {
            self.launcher.enabled = self.cfg.auto.enabled;
            self.launcher.grace_ns = (self.cfg.auto.grace_secs as f64 * 1e9) as u64;
        }
        if fx.toggle_test_pattern {
            self.rt.test_pattern = !self.rt.test_pattern;
        }
        if let Some(open) = fx.toggle_settings {
            self.set_settings(open);
        }
        if fx.screenshot {
            if let Some(v) = &self.viewer {
                v.render.send(RenderCmd::Screenshot);
            }
        }
        if fx.ls_scale_now {
            if let Some(v) = &self.viewer {
                // Prefer the hotkey LS itself is configured with (read-only from its settings).
                let hk = lossless::configured_hotkey().unwrap_or_else(|| self.cfg.lossless.ls_hotkey.clone());
                if let Err(e) = lossless::scale_now(v.hwnd.0 as isize, &hk) {
                    self.toast(&format!("Lossless Scaling: {e}"));
                }
            }
        }
        if fx.ls_open_guide {
            if let Err(e) = lossless::open_guide() {
                self.toast(&format!("Guide: {e}"));
            }
        }
        if fx.learn_no_signal {
            self.learn_no_signal();
        }
        if fx.open_config_file {
            let _ = self.cfg.save();
            if let Err(e) = std::process::Command::new("notepad.exe").arg(crate::core::config::config_path()).spawn() {
                self.toast(&format!("Could not open the config: {e}"));
            }
        }
        if fx.save_config {
            let _ = self.cfg.save();
        }
        self.sections_dirty = true;
        self.push_overlay();
    }

    fn learn_no_signal(&mut self) {
        if self.viewer.is_none() || self.learn.is_some() {
            return;
        }
        let live = self.session.sink.signal.lock().map(|d| d.is_changing(clock::now_ns())).unwrap_or(false);
        if live {
            self.toast("The picture is live. Turn the console off first, then press Learn.");
            return;
        }
        self.learn = Some(LearnJob { phase: LearnPhase::Viewer, until: clock::now_ns() + 2_500_000_000, prints: Vec::new() });
        self.toast("Learning the \"no signal\" screen (about 6 s)...");
    }

    /// Drive the learn job: sample probes (4 Hz) in the viewer mode, then in the watch mode,
    /// then store every fingerprint seen and return to the normal mode.
    fn tick_learn(&mut self, now: u64) {
        if self.viewer.is_none() {
            self.learn = None;
        }
        let Some(job) = self.learn.as_mut() else { return };
        if self.session.pending.is_some() || !self.session.is_open() {
            job.until = now + 2_500_000_000; // count from when the stream is actually open
            return;
        }
        if let Ok(mut d) = self.session.sink.signal.lock() {
            if let Some(p) = d.last_probe() {
                // Learn every distinct non-uniform picture seen (tolerant templates).
                if p.stddev >= d.uniform_stddev && !d.matches_known(&p) {
                    job.prints.push(d.learn_no_signal(&p));
                }
            }
        }
        if now < job.until {
            return;
        }
        match job.phase {
            LearnPhase::Viewer => {
                job.phase = LearnPhase::Watch;
                job.until = now + 2_500_000_000;
                self.sync_capture(now); // in-place switch to the watcher's mode
            }
            LearnPhase::Watch => {
                let prints = std::mem::take(&mut job.prints);
                self.learn = None;
                let mut added = 0;
                for hex in &prints {
                    if !self.cfg.auto.no_signal_fingerprints.contains(hex) {
                        self.cfg.auto.no_signal_fingerprints.push(hex.clone());
                        added += 1;
                    }
                }
                let _ = self.cfg.save();
                zlog!("signal: learned {} no-signal template(s) ({added} new)", prints.len());
                self.sync_capture(now); // in-place switch back, detector reset with the new fingerprints
                self.toast(&if prints.is_empty() {
                    "Nothing to learn: the picture is already recognised as no signal".to_string()
                } else {
                    format!("Learned the \"no signal\" screen ({} pattern{})", prints.len(), if prints.len() == 1 { "" } else { "s" })
                });
            }
        }
    }

    // ---------------- periodic work ----------------

    fn tick(&mut self) {
        let now = clock::now_ns();
        // Resume from sleep: a USB stream can come back silently dead (no error from Media
        // Foundation). Reopen the device once. A wall-clock jump of > 30 s between ticks (they
        // run at least every second) means the PC was asleep. Plain stalls never reopen the
        // device: this card stops streaming by itself when the console is off.
        let wall = std::time::SystemTime::now();
        if let Some(prev) = self.last_wall {
            if wall.duration_since(prev).is_ok_and(|d| d.as_secs() > 30) && self.session.is_open() {
                zlog!("app: resumed from sleep - reopening the capture device once");
                self.session.backoff_ms = 1000;
                self.session.fail(now, "Resumed from sleep, reconnecting".into());
            }
        }
        self.last_wall = Some(wall);
        self.tick_session(now);
        self.tick_learn(now);
        self.tick_watcher(now);
        self.tick_viewer(now);
        self.rebuild_sections(false);
    }

    /// Finished opens, device loss, and backoff reopen. Only a real failure (device lost,
    /// unplugged, in use, open failed) reopens the device; "no signal" never does.
    fn tick_session(&mut self, now: u64) {
        self.poll_open(now);
        let mut lost = None;
        for e in self.session.sink.take_events() {
            match e {
                CaptureEvent::DeviceLost(m) => lost = Some(m),
                CaptureEvent::Error(m) => zlog!("capture: {m}"),
            }
        }
        // A loss event for a session that already failed (e.g. reported by both the open result
        // and the capture callback) must not fail it twice and double the backoff.
        if let Some(m) = lost.filter(|_| self.session.is_open()) {
            self.session.fail(now, m.clone());
            self.toast(&m);
            self.push_overlay();
        }
        if !self.session.is_open() && self.session.pending.is_none() && self.session.retry_at.is_some_and(|t| now >= t) {
            self.sync_capture(now);
        }
    }

    fn tick_viewer(&mut self, now: u64) {
        let Some(v) = self.viewer.as_mut() else { return };
        if now.saturating_sub(v.last_poll) < 100_000_000 {
            return;
        }
        v.last_poll = now;
        if v.test_mode_switch.as_ref().is_some_and(|(t, _)| now >= *t) && self.session.cap.is_some() {
            let (_, key) = v.test_mode_switch.take().unwrap();
            match self.rt.modes.iter().position(|m| m.key().eq_ignore_ascii_case(&key)) {
                Some(i) => {
                    zlog!("test: Settings mode change to {key}");
                    self.apply_action(UiAction::Set(SettingId::Mode, Value::Index(i)));
                }
                None => zlog!("test: mode {key} not in the picker"),
            }
            return;
        }
        // While the device is gone (open failed / not connected, between retries), the session's
        // sink is a fresh one per retry whose detector would say Unknown and reset the grace timer
        // every second. Treat that time as Lost(DeviceGone) so an unplug closes the viewer after
        // the same grace period as a console power-off; the watcher reopens it on replug.
        let device_missing = !self.session.is_open() && self.session.pending.is_none() && !self.session.error.is_empty();
        let (state, reason) = if device_missing {
            (SignalState::Lost, Some(LossReason::DeviceGone))
        } else {
            self.session.sink.signal.lock().map(|d| d.state(now)).unwrap_or((SignalState::Unknown, None))
        };
        let status = if !self.session.is_open() {
            if self.session.error.is_empty() { "Connecting…".to_string() } else { self.session.error.clone() }
        } else {
            match (state, reason) {
                (SignalState::Lost, Some(LossReason::DeviceGone)) => "Reconnecting…".into(),
                (SignalState::Lost, _) => "No signal".into(),
                _ => String::new(),
            }
        };
        let auto_allowed = self.opts.soak_secs.is_none() && self.learn.is_none();
        if auto_allowed {
            if let Some(AutoEvent::CloseViewer) = self.launcher.update(now, state) {
                zlog!("viewer: no signal for {:.1} s -> closing", self.cfg.auto.grace_secs);
                self.close_viewer(false);
                return;
            }
        }
        let mut overlay_dirty = false;
        if status != self.rt.status {
            self.rt.status = status;
            overlay_dirty = true;
        }
        let v = self.viewer.as_mut().unwrap();
        if self.cfg.ui.show_stats && now.saturating_sub(v.last_lines) > 1_000_000_000 {
            v.last_lines = now;
            overlay_dirty = true;
        }
        if now.saturating_sub(v.last_ls) > 3_000_000_000 {
            v.last_ls = now;
            let s = lossless::status();
            if s != self.rt.ls_status {
                self.rt.ls_status = s;
                self.sections_dirty = true;
            }
        }
        if overlay_dirty {
            self.push_overlay();
        }
        // Soak test.
        if let Some(secs) = self.opts.soak_secs {
            let v = self.viewer.as_mut().unwrap();
            if now.saturating_sub(v.last_soak) >= 10_000_000_000 {
                v.last_soak = now;
                let t = (now - v.started) as f64 / 1e9;
                let (o, c) = super::capture::device_counts();
                let line = format!("soak t={t:.0}s | {} | ws {:.1} MB | upload {} | device opens {o} closes {c}", self.session.sink.stats.summary_line(), util::working_set_bytes() as f64 / 1e6, UploadMethod::from_env().name());
                println!("{line}");
                zlog!("{line}");
            }
            if now.saturating_sub(v.started) >= secs as u64 * 1_000_000_000 {
                zlog!("soak: done after {secs} s");
                self.quit = true;
            }
        }
    }
}
