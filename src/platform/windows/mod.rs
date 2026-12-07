//! Windows platform: Media Foundation capture, D3D11 flip-model renderer, WASAPI audio,
//! Direct2D UI, tray agent. OWNER: Windows video agent (integration point for all modules).
pub mod app;
pub mod audio;
pub mod autostart;
pub mod bench;
pub mod capture;
pub mod fake;
pub mod lossless;
pub mod loopback;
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
    if opts.loopback {
        return loopback::run(&opts);
    }
    if opts.bench_secs.is_some() {
        return bench::run_bench(&opts);
    }
    if let Some(p) = opts.screenshot_path.clone() {
        return bench::run_screenshot(&opts, &p);
    }
    app::run(opts)
}

/// Pick the capture device.
///
/// * A device is remembered (id or name): use only that device. If it is not connected the
///   result is None ("not connected"). Zero never silently falls back to a webcam and
///   overwrites the user's choice (e.g. at login before the card has enumerated).
/// * Nothing remembered (first run): the device that looks most like a capture card. Webcams
///   and virtual cameras are never picked automatically.
pub fn pick_device(devs: &[DeviceInfo], cfg: &DeviceCfg) -> Option<DeviceInfo> {
    if !cfg.id.is_empty() || !cfg.name.is_empty() {
        let by_id = devs.iter().find(|d| !cfg.id.is_empty() && d.id.eq_ignore_ascii_case(&cfg.id));
        let by_name = || devs.iter().find(|d| !cfg.name.is_empty() && d.name == cfg.name);
        return by_id.or_else(by_name).cloned();
    }
    let lower = |d: &DeviceInfo| d.name.to_ascii_lowercase();
    let webcam = |n: &str| {
        ["webcam", "camera", "facetime", "integrated", "virtual", " ir ", "broadcast", "droidcam", "obs", "iriun", "epoccam", "snap"]
            .iter()
            .any(|w| n.contains(w))
    };
    let capture_like = |n: &str| {
        ["capture", "hdmi", "ugreen", "elgato", "cam link", "avermedia", "magewell", "usb video", "ms2130", "ms2109", "game"]
            .iter()
            .any(|w| n.contains(w))
    };
    devs.iter()
        .find(|d| capture_like(&lower(d)) && !webcam(&lower(d)))
        .or_else(|| devs.iter().find(|d| !webcam(&lower(d))))
        .cloned()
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
        // Remembered card missing: never fall back to the webcam.
        let cfg = DeviceCfg { id: "gone".into(), name: "UGREEN 15389".into(), ..Default::default() };
        let only_cam = vec![DeviceInfo { name: "NVIDIA Broadcast".into(), id: "c".into() }, devs[0].clone()];
        assert!(pick_device(&only_cam, &cfg).is_none());
        // Port changed (new id) but same name: found by name.
        assert_eq!(pick_device(&devs, &cfg).unwrap().id, "b");
        // First run with only webcams: nothing picked.
        assert!(pick_device(&only_cam, &DeviceCfg::default()).is_none());
    }
}
