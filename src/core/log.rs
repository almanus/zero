//! Tiny file + stderr logger. Never call this from the per-frame hot path except on errors.
//!
//! If the log file cannot be opened at start-up (seen at Windows login: Zero started by the Run
//! key wrote nothing all session), it is retried on later writes, at most every 5 seconds.
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::Mutex;

struct Log {
    file: Option<File>,
    last_try_ns: u64,
}

static LOG: Mutex<Log> = Mutex::new(Log { file: None, last_try_ns: 0 });

fn open() -> Option<File> {
    let dir = crate::core::config::config_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("zero.log");
    // Keep the log small: start over when it exceeds 2 MB.
    let truncate = std::fs::metadata(&path).map(|m| m.len() > 2_000_000).unwrap_or(false);
    OpenOptions::new().create(true).append(!truncate).write(true).truncate(truncate).open(&path).ok()
}

/// "2026-12-10 09:08:57 UTC" from the system clock (no date crate needed).
pub fn utc_now_string() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + (m <= 2) as i64;
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC", rem / 3600, rem % 3600 / 60, rem % 60)
}

pub fn init() {
    let mut g = LOG.lock().unwrap();
    g.file = open();
    g.last_try_ns = crate::core::clock::now_ns();
    drop(g);
    let args: Vec<String> = std::env::args().skip(1).collect();
    write(&format!("=== Zero {} started {} (args: {}) ===", env!("CARGO_PKG_VERSION"), utc_now_string(), if args.is_empty() { "none".into() } else { args.join(" ") }));
}

pub fn write(msg: &str) {
    let now = crate::core::clock::now_ns();
    let t = now as f64 / 1e9;
    let line = format!("[{t:10.3}] {msg}\n");
    eprint!("{line}");
    if let Ok(mut g) = LOG.lock() {
        if g.file.is_none() && now.saturating_sub(g.last_try_ns) >= 5_000_000_000 {
            g.last_try_ns = now;
            g.file = open();
            if let Some(f) = g.file.as_mut() {
                let _ = f.write_all(format!("[{t:10.3}] (log file opened late, earlier lines only went to stderr; {})\n", utc_now_string()).as_bytes());
            }
        }
        if let Some(f) = g.file.as_mut() {
            if f.write_all(line.as_bytes()).is_err() {
                g.file = None; // reopen on a later write
            }
        }
    }
}

#[macro_export]
macro_rules! zlog {
    ($($arg:tt)*) => { $crate::core::log::write(&format!($($arg)*)) };
}

#[cfg(test)]
mod tests {
    #[test]
    fn utc_format_shape() {
        let s = super::utc_now_string();
        assert_eq!(s.len(), 23, "{s}");
        assert!(s.starts_with("20") && s.ends_with(" UTC"));
    }
}
