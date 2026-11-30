//! Tray icon smoke test: spawn the icon, exercise the cross-thread setters, then drop it.
//!
//!     cargo run --example tray_demo -- [SECONDS] [--notify]
//!
//! While it runs you can left-click (Open) or right-click (menu) the "0" icon; commands are
//! printed. The process exits by itself after SECONDS (default 5) and removes the icon.
#[cfg(windows)]
fn main() {
    use std::time::{Duration, Instant};
    use zero::platform::windows::tray::{Tray, TrayCommand};

    let args: Vec<String> = std::env::args().skip(1).collect();
    let secs: u64 = args.iter().find_map(|a| a.parse().ok()).unwrap_or(5);
    let notify = args.iter().any(|a| a == "--notify");

    let t0 = Instant::now();
    let tray = Tray::spawn(Box::new(|c: TrayCommand| println!("command: {c:?}"))).expect("tray spawn");
    println!("spawned in {:.1} ms", t0.elapsed().as_secs_f64() * 1000.0);
    std::thread::sleep(Duration::from_millis(300));
    println!("icon visible: {}", tray.icon_visible());

    // Setters from another thread than the tray thread (and than this one).
    std::thread::scope(|s| {
        s.spawn(|| {
            tray.set_tooltip("Zero - tray demo (watching for signal)");
            tray.set_paused(true);
            std::thread::sleep(Duration::from_millis(500));
            tray.set_paused(false);
            if notify {
                tray.notify("Zero", "Tray demo notification (silent)");
            }
        });
    });
    println!("setters done; icon visible: {}", tray.icon_visible());
    std::thread::sleep(Duration::from_secs(secs.saturating_sub(1)));

    let t1 = Instant::now();
    drop(tray);
    println!("dropped (icon removed, thread joined) in {:.1} ms", t1.elapsed().as_secs_f64() * 1000.0);
}

#[cfg(not(windows))]
fn main() {}
