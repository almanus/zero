// Release builds on Windows are GUI-subsystem (no console window). CLI commands re-attach to
// the parent console (see platform::windows::util::attach_console).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use zero::platform::{self, Options};

fn main() {
    zero::core::clock::init();
    zero::core::log::init();
    let opts = Options::from_args(std::env::args().skip(1));
    if opts.help {
        platform::print_help();
        return;
    }
    let code = platform::os::run(opts);
    std::process::exit(code);
}
