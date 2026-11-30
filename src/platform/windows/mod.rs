//! Windows platform: Media Foundation capture, D3D11 flip-model renderer, WASAPI audio,
//! Direct2D UI, tray agent. OWNER: Windows video agent (integration point for all modules).
pub mod audio;
pub mod autostart;
pub mod capture;
pub mod lossless;
pub mod render;
pub mod tray;
pub mod ui;
pub mod util;

use crate::core::modes;
use crate::platform::{CaptureBackend, Options};

/// App entry point. STUB: only `--list-modes` works so far.
pub fn run(opts: Options) -> i32 {
    util::attach_console();
    if opts.list_modes {
        return list_modes_cli();
    }
    crate::zlog!("viewer not implemented yet");
    1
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
