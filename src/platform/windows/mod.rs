//! Windows platform: Media Foundation capture, D3D11 flip-model renderer, WASAPI audio,
//! Direct2D UI, tray agent. OWNER: Windows video agent (integration point for all modules).
pub mod app;
pub mod audio;
pub mod autostart;
pub mod bench;
pub mod capture;
pub mod fake;
pub mod lossless;
pub mod render;
pub mod screenshot;
pub mod tray;
pub mod ui;
pub mod util;
pub mod window;

use crate::core::config::DeviceCfg;
use crate::core::modes::{self, DeviceInfo};
use crate::platform::{CaptureBackend, Options};

/// App entry point.
pub fn run(opts: Options) -> i32 {
    util::attach_console();
    if opts.list_modes {
        return list_modes_cli();
    }
    if opts.bench_secs.is_some() {
        return bench::run_bench(&opts);
    }
    if let Some(p) = opts.screenshot_path.clone() {
        return bench::run_screenshot(&opts, &p);
    }
    app::run(opts)
}

/// Pick the capture device: remembered id, then remembered name, then the first device that
/// does not look like a webcam, then the first device.
pub fn pick_device(devs: &[DeviceInfo], cfg: &DeviceCfg) -> Option<DeviceInfo> {
    if !cfg.id.is_empty() {
        if let Some(d) = devs.iter().find(|d| d.id.eq_ignore_ascii_case(&cfg.id)) {
            return Some(d.clone());
        }
    }
    if !cfg.name.is_empty() {
        if let Some(d) = devs.iter().find(|d| d.name == cfg.name) {
            return Some(d.clone());
        }
    }
    let webcam = |n: &str| {
        let n = n.to_ascii_lowercase();
        ["webcam", "camera", "facetime", "integrated", "virtual", " ir "].iter().any(|w| n.contains(w))
    };
    devs.iter().find(|d| !webcam(&d.name)).or_else(|| devs.first()).cloned()
}

pub fn list_modes_cli() -> i32 {
    let _com = util::ComGuard::init_mta();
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn picks_capture_card_over_webcam() {
        let devs = vec![DeviceInfo { name: "GENERAL WEBCAM".into(), id: "a".into() }, DeviceInfo { name: "UGREEN 15389".into(), id: "b".into() }];
        assert_eq!(pick_device(&devs, &DeviceCfg::default()).unwrap().id, "b");
        let cfg = DeviceCfg { id: "A".into(), ..Default::default() };
        assert_eq!(pick_device(&devs, &cfg).unwrap().id, "a");
    }
}
