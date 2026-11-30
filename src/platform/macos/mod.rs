//! macOS platform: AVFoundation capture, Metal (CAMetalLayer) renderer, CoreAudio bridge,
//! AppKit UI, menu-bar agent. OWNER: macOS agent. STUB.
use crate::platform::Options;

pub fn run(_opts: Options) -> i32 {
    eprintln!("macOS backend not implemented yet");
    1
}
