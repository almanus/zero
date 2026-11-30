//! Checks for the small Windows system modules (autostart + Lossless Scaling).
//!
//!     cargo run --example system_check -- [autostart] [lossless] [sendtest] [sendtest-bg] [guide]
//!
//! * autostart: set_enabled(true) -> is_enabled() -> set_enabled(false); always ends DISABLED.
//! * lossless: install/running status (cached), Steam libraries, LS hotkey from Settings.xml.
//! * guide: writes LOSSLESS-SETUP.md to the config dir (does not open it).
//! * sendtest: opens a small test window for ~0.5 s and checks that `scale_now` focuses it and
//!   injects a harmless chord (Ctrl+Alt+Shift+F24) that the window receives. `sendtest-bg`
//!   does the same with the window starting in the background (not activated).
//!
//! With no arguments runs autostart + lossless + guide.
#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let all = args.is_empty();
    let has = |s: &str| all || args.iter().any(|a| a == s);
    let mut failed = false;
    if has("autostart") {
        failed |= !autostart_check();
    }
    if has("lossless") {
        lossless_check();
    }
    if has("guide") {
        match zero::platform::windows::lossless::write_guide() {
            Ok(p) => println!("guide written: {}", p.display()),
            Err(e) => {
                println!("guide FAILED: {e}");
                failed = true;
            }
        }
    }
    if !all && args.iter().any(|a| a == "sendtest") {
        failed |= !send_test::run(false);
    }
    if !all && args.iter().any(|a| a == "sendtest-bg") {
        // Same, but the test window starts in the background (not activated).
        failed |= !send_test::run(true);
    }
    std::process::exit(failed as i32);
}

#[cfg(windows)]
fn autostart_check() -> bool {
    use zero::platform::windows::autostart as a;
    println!("== autostart");
    println!("before: enabled={} registered={:?}", a::is_enabled(), a::registered_command());
    let mut ok = true;
    match a::set_enabled(true) {
        Ok(()) => {
            let cmd = a::registered_command();
            let en = a::is_enabled();
            println!("after set_enabled(true): enabled={en} registered={cmd:?} expected={:?}", a::command_line().ok());
            ok &= en && cmd == a::command_line().ok();
        }
        Err(e) => {
            println!("set_enabled(true) FAILED: {e}");
            ok = false;
        }
    }
    if let Err(e) = a::set_enabled(false) {
        println!("set_enabled(false) FAILED: {e}");
        ok = false;
    }
    // Disabling twice must be fine too.
    ok &= a::set_enabled(false).is_ok();
    let (en, cmd) = (a::is_enabled(), a::registered_command());
    println!("after set_enabled(false): enabled={en} registered={cmd:?}");
    ok &= !en && cmd.is_none();
    println!("autostart: {}", if ok { "PASS (left disabled)" } else { "FAIL" });
    ok
}

#[cfg(windows)]
fn lossless_check() {
    use std::time::Instant;
    use zero::platform::windows::lossless as ls;
    println!("== lossless scaling");
    println!("steam dir: {:?}", ls::steam_dir());
    println!("steam libraries: {:?}", ls::steam_libraries());
    println!("install dir: {:?}", ls::install_dir());
    println!("running: {}", ls::is_running());
    let t = Instant::now();
    let s1 = ls::status();
    let first = t.elapsed();
    let t = Instant::now();
    let s2 = ls::status();
    let cached = t.elapsed();
    println!("status: {s1:?} ({:.2} ms), cached {s2:?} ({:.4} ms)", first.as_secs_f64() * 1e3, cached.as_secs_f64() * 1e3);
    println!("settings: {:?}", ls::settings_path());
    println!("configured hotkey: {:?}", ls::configured_hotkey());
}

#[cfg(windows)]
mod send_test {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState;
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::w;

    static GOT: AtomicU32 = AtomicU32::new(0);

    unsafe extern "system" fn wndproc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        if (m == WM_KEYDOWN || m == WM_SYSKEYDOWN) && wp.0 == 0x87 {
            let down = |vk: i32| unsafe { GetKeyState(vk) } < 0;
            let mut f = 1;
            if down(0x11) {
                f |= 2;
            }
            if down(0x12) {
                f |= 4;
            }
            if down(0x10) {
                f |= 8;
            }
            GOT.store(f, Ordering::SeqCst);
        }
        unsafe { DefWindowProcW(h, m, wp, lp) }
    }

    pub fn run(background: bool) -> bool {
        println!("== sendtest (focus + SendInput Ctrl+Alt+Shift+F24 into a test window)");
        unsafe {
            let hinst = GetModuleHandleW(None).unwrap();
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: hinst.into(),
                lpszClassName: w!("ZeroSendTest"),
                ..Default::default()
            };
            RegisterClassExW(&wc);
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST,
                w!("ZeroSendTest"),
                w!("Zero - Lossless Scaling hotkey test"),
                WS_OVERLAPPEDWINDOW,
                100,
                100,
                420,
                120,
                None,
                None,
                Some(hinst.into()),
                None,
            )
            .unwrap();
            let _ = ShowWindow(hwnd, if background { SW_SHOWNOACTIVATE } else { SW_SHOW });
            let pump = |ms: u64| {
                let end = Instant::now() + Duration::from_millis(ms);
                let mut msg = MSG::default();
                while Instant::now() < end {
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            };
            pump(100);
            let t = Instant::now();
            let fg_before = GetForegroundWindow() == hwnd;
            let f = zero::platform::windows::lossless::bring_to_foreground(hwnd.0 as isize);
            let t_focus = t.elapsed();
            let r = f.and_then(|_| zero::platform::windows::lossless::scale_now(hwnd.0 as isize, "Ctrl+Alt+Shift+F24"));
            let took = t.elapsed();
            println!("already foreground before: {fg_before}; focus took {:.1} ms", t_focus.as_secs_f64() * 1e3);
            pump(250);
            let got = GOT.load(Ordering::SeqCst);
            let _ = DestroyWindow(hwnd);
            pump(50);
            println!("scale_now -> {r:?} in {:.1} ms; window saw F24={} ctrl={} alt={} shift={}", took.as_secs_f64() * 1e3, got & 1 != 0, got & 2 != 0, got & 4 != 0, got & 8 != 0);
            let ok = r.is_ok() && got == 15;
            println!("sendtest: {}", if ok { "PASS" } else { "FAIL" });
            ok
        }
    }
}

#[cfg(not(windows))]
fn main() {}
