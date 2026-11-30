//! macOS platform: AVFoundation capture, Metal (CAMetalLayer) renderer, CoreAudio bridge,
//! AppKit UI, menu-bar agent. OWNER: macOS agent.
//!
//! Threads: main (AppKit run loop: UI, menu bar, 10 Hz housekeeping timer), the capture
//! delegate's serial user-interactive dispatch queue (publishes frames into the single-slot
//! mailbox), the render thread (sleeps on a semaphore, presents the newest frame), and the
//! CoreAudio IO threads.
pub mod app;
pub mod audio;
pub mod autostart;
pub mod capture;
pub mod menubar;
pub mod render;
pub mod screenshot;
pub mod ui;
pub mod window;

use crate::core::config::Config;
use crate::core::modes;
use crate::core::signal::SignalDetector;
use crate::core::stats::PresentTiming;
use crate::platform::{CaptureBackend, CaptureSink, Options};
use dispatch2::{DispatchSemaphore, DispatchTime};
use std::sync::Arc;

pub fn run(opts: Options) -> i32 {
    if opts.list_modes {
        return list_modes_cli();
    }
    if let Some(secs) = opts.bench_secs {
        return bench(secs, opts.mode.as_deref());
    }
    let Some(mtm) = objc2::MainThreadMarker::new() else {
        eprintln!("Zero must run on the main thread");
        return 1;
    };
    app::run(mtm, opts)
}

pub fn list_modes_cli() -> i32 {
    let devs = capture::Capture::list_devices();
    if devs.is_empty() {
        println!("No video capture devices found.");
        return 1;
    }
    for d in &devs {
        println!("DEVICE  {}\n        id: {}", d.name, d.id);
        match capture::Capture::list_modes(d) {
            Ok(ms) => {
                let auto = modes::select_mode(&ms, None);
                for (i, m) in ms.iter().enumerate() {
                    let mark = if Some(i) == auto { "  <- default" } else { "" };
                    println!("  #{:<3} {:<34} {:>7.1} MB/s{}", m.native_index, m.label(), m.bandwidth_mb_s(), mark);
                }
            }
            Err(e) => println!("  (could not read modes: {e})"),
        }
    }
    0
}

/// Wait (up to 60 s) for the camera permission prompt when running from a terminal.
fn ensure_camera_permission() -> bool {
    match capture::permission(true) {
        capture::Permission::Authorized => true,
        capture::Permission::Denied => false,
        capture::Permission::NotDetermined => {
            let (tx, rx) = std::sync::mpsc::channel();
            capture::request_permission(true, move |g| {
                let _ = tx.send(g);
            });
            rx.recv_timeout(std::time::Duration::from_secs(60)).unwrap_or(false)
        }
    }
}

/// Headless capture benchmark: arrival -> consumer wake-up timing, fps, drops, OS capture age.
fn bench(secs: u32, mode_key: Option<&str>) -> i32 {
    if !ensure_camera_permission() {
        eprintln!("camera permission denied (System Settings > Privacy & Security > Camera)");
        return 1;
    }
    let cfg = Config::load();
    let devs = capture::Capture::list_devices();
    let dev = devs
        .iter()
        .find(|d| !cfg.device.id.is_empty() && d.id == cfg.device.id)
        .or_else(|| devs.iter().find(|d| d.name == cfg.device.name))
        .or_else(|| devs.first())
        .cloned();
    let Some(dev) = dev else {
        eprintln!("no capture device");
        return 1;
    };
    let ms = match capture::Capture::list_modes(&dev) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let pref = mode_key.map(str::to_string).or_else(|| Some(cfg.device.mode.clone()).filter(|m| !m.is_empty()));
    let Some(i) = modes::select_mode(&ms, pref.as_deref()) else {
        eprintln!("no usable mode");
        return 1;
    };
    let mode = ms[i].clone();
    let sem = DispatchSemaphore::new(0);
    let s2 = sem.clone();
    let now = crate::core::clock::now_ns();
    let sink = Arc::new(CaptureSink::new(
        Box::new(move || {
            s2.signal();
        }),
        SignalDetector::new(now, &cfg.auto.no_signal_fingerprints),
    ));
    sink.stats.reset(mode.frame_interval_ns());
    println!("bench: {} {} for {secs} s", dev.name, mode.label());
    let mut cap = match capture::Capture::open(&dev, &mode, sink.clone()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("open failed: {e}");
            return 1;
        }
    };
    let end = now + secs as u64 * 1_000_000_000;
    let mut next_print = now + 1_000_000_000;
    loop {
        sem.wait(DispatchTime::NOW.time(100_000_000));
        let t = crate::core::clock::now_ns();
        if let Some(f) = sink.mailbox.take() {
            sink.stats.on_present(PresentTiming { arrival_ns: f.arrival_ns, upload_done_ns: t, present_ns: t, device_age_ns: f.device_age_ns });
        }
        if t >= next_print {
            next_print += 1_000_000_000;
            println!("{}", sink.stats.summary_line());
        }
        if t >= end {
            break;
        }
    }
    use crate::platform::CaptureBackend as _;
    cap.stop();
    println!("final: {}", sink.stats.summary_line());
    0
}
