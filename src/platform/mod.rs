//! Platform layer. Each OS module implements the same shape:
//!
//! ```text
//! platform::os::run(Options) -> i32            app entry (tray/menu-bar agent + viewer)
//! platform::os::capture::Capture: CaptureBackend
//! platform::os::audio::AudioBridge: AudioBackend
//! ```
//! The traits below are the shared interface; everything OS-specific stays inside
//! `platform/windows` or `platform/macos` so the other OS can be tested independently.
use crate::core::config::AudioCfg;
use crate::core::mailbox::Mailbox;
use crate::core::modes::{DeviceInfo, VideoMode};
use crate::core::signal::SignalDetector;
use crate::core::stats::Stats;
use crate::core::ui_model::AudioDevice;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(windows)]
pub mod windows;
#[cfg(windows)]
pub use self::windows as os;

#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "macos")]
pub use self::macos as os;

/// Events the capture side reports asynchronously.
#[derive(Clone, Debug, PartialEq)]
pub enum CaptureEvent {
    /// Device unplugged / stream ended with an error.
    DeviceLost(String),
    /// Non-fatal error worth logging.
    Error(String),
}

/// Shared between the capture callback (producer) and the renderer (consumer).
/// `F` is the platform frame handle (it keeps the OS buffer alive until dropped).
pub struct CaptureSink<F> {
    pub mailbox: Mailbox<F>,
    pub stats: Stats,
    pub signal: Mutex<SignalDetector>,
    pub events: Mutex<Vec<CaptureEvent>>,
    /// Called after every `mailbox.put` to wake the render loop (e.g. SetEvent).
    pub wake: Box<dyn Fn() + Send + Sync>,
    pub stopped: AtomicBool,
}

impl<F> CaptureSink<F> {
    pub fn new(wake: Box<dyn Fn() + Send + Sync>, signal: SignalDetector) -> Self {
        CaptureSink {
            mailbox: Mailbox::new(),
            stats: Stats::new(),
            signal: Mutex::new(signal),
            events: Mutex::new(Vec::new()),
            wake,
            stopped: AtomicBool::new(false),
        }
    }
    pub fn push_event(&self, e: CaptureEvent) {
        if let Ok(mut v) = self.events.lock() {
            v.push(e);
        }
        (self.wake)();
    }
    pub fn take_events(&self) -> Vec<CaptureEvent> {
        self.events.lock().map(|mut v| std::mem::take(&mut *v)).unwrap_or_default()
    }
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
}

/// Video capture backend (Media Foundation on Windows, AVFoundation on macOS).
pub trait CaptureBackend: Sized + Send {
    type Frame: Send + 'static;
    fn list_devices() -> Vec<DeviceInfo>;
    /// All native modes of a device (not deduped/sorted).
    fn list_modes(device: &DeviceInfo) -> Result<Vec<VideoMode>, String>;
    /// Start streaming `mode`. Every frame goes into `sink.mailbox` followed by `(sink.wake)()`.
    fn open(device: &DeviceInfo, mode: &VideoMode, sink: std::sync::Arc<CaptureSink<Self::Frame>>) -> Result<Self, String>;
    fn stop(&mut self);
}

/// Console audio: capture endpoint -> output endpoint with a minimal buffer.
pub trait AudioBackend: Sized {
    fn list_inputs() -> Vec<AudioDevice>;
    fn list_outputs() -> Vec<AudioDevice>;
    /// `video_device_name` is used to auto-pick the card's own audio input when `cfg.input` is empty.
    fn start(cfg: &AudioCfg, video_device_name: &str) -> Result<Self, String>;
    fn set_volume(&self, v: f32);
    fn set_muted(&self, muted: bool);
    fn set_delay_ms(&self, ms: u32);
    /// Human readable latency breakdown for the stats overlay.
    fn latency_info(&self) -> String;
    fn stop(&mut self);
}

/// Command-line options (shared).
#[derive(Clone, Debug, Default)]
pub struct Options {
    pub help: bool,
    /// Print devices and every supported mode, then exit.
    pub list_modes: bool,
    /// Start as the background agent (tray/menu bar) and only open the viewer on signal.
    pub background: bool,
    /// Override the mode for this run, e.g. "1920x1080@60:NV12".
    pub mode: Option<String>,
    /// Headless capture benchmark for N seconds (prints timing stats), then exit.
    pub bench_secs: Option<u32>,
    /// Open the viewer with the stopwatch overlay on.
    pub stopwatch: bool,
    /// Run for N seconds then exit, logging stats every 10 s (soak test).
    pub soak_secs: Option<u32>,
    /// Save a screenshot of the first good frame to this path and exit (for automated checks).
    pub screenshot_path: Option<String>,
    /// HDMI loopback latency test (PC HDMI out -> card input), Windows only.
    pub loopback: bool,
    /// Transitions per mode for the loopback test (default 60).
    pub loopback_trials: Option<u32>,
}

impl Options {
    pub fn from_args(args: impl Iterator<Item = String>) -> Options {
        let mut o = Options::default();
        let mut it = args.peekable();
        while let Some(a) = it.next() {
            match a.as_str() {
                "-h" | "--help" => o.help = true,
                "--list-modes" | "--list" => o.list_modes = true,
                "--background" => o.background = true,
                "--mode" => o.mode = it.next(),
                "--bench" => o.bench_secs = it.next().and_then(|s| s.parse().ok()).or(Some(10)),
                "--soak" => o.soak_secs = it.next().and_then(|s| s.parse().ok()).or(Some(1800)),
                "--stopwatch" => o.stopwatch = true,
                "--screenshot" => o.screenshot_path = it.next(),
                "--loopback" => o.loopback = true,
                "--trials" => o.loopback_trials = it.next().and_then(|s| s.parse().ok()),
                _ => eprintln!("unknown argument {a:?} (try --help)"),
            }
        }
        o
    }
}

pub fn print_help() {
    println!(
        "Zero - ultra-low-latency capture card viewer\n\n\
         USAGE: Zero [options]\n\n\
           (no options)        open the viewer now (and the tray agent)\n\
           --background        start as tray agent; open/close the viewer with the console\n\
           --list-modes        print capture devices and every supported mode\n\
           --mode KEY          use a mode for this run, e.g. 1920x1080@60:YUY2\n\
           --bench SECS        headless capture benchmark (timing stats), then exit\n\
           --soak SECS         run the viewer for SECS, logging stats every 10 s\n\
           --stopwatch         start with the latency stopwatch overlay\n\
           --screenshot PATH   save the first good frame as PNG and exit\n\
           --loopback          HDMI loopback latency test (PC HDMI out -> card in; Windows)\n\
           --trials N          transitions per mode for --loopback (default 60)\n"
    );
}
