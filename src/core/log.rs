//! Tiny file + stderr logger. Never call this from the per-frame hot path except on errors.
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::Mutex;

static LOG: Mutex<Option<File>> = Mutex::new(None);

pub fn init() {
    let dir = crate::core::config::config_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("zero.log");
    // Keep the log small: truncate if > 2 MB.
    let truncate = std::fs::metadata(&path).map(|m| m.len() > 2_000_000).unwrap_or(false);
    let f = OpenOptions::new()
        .create(true)
        .append(!truncate)
        .write(true)
        .truncate(truncate)
        .open(&path)
        .ok();
    *LOG.lock().unwrap() = f;
}

pub fn write(msg: &str) {
    let t = crate::core::clock::now_ns() as f64 / 1e9;
    let line = format!("[{t:10.3}] {msg}\n");
    eprint!("{line}");
    if let Ok(mut g) = LOG.lock() {
        if let Some(f) = g.as_mut() {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

#[macro_export]
macro_rules! zlog {
    ($($arg:tt)*) => { $crate::core::log::write(&format!($($arg)*)) };
}
