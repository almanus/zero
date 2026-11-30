//! Monotonic process clock in nanoseconds.
//! `Instant` is QPC on Windows and mach_absolute_time on macOS, so this is cheap and precise.
use std::sync::OnceLock;
use std::time::Instant;

static START: OnceLock<Instant> = OnceLock::new();

pub fn init() {
    START.get_or_init(Instant::now);
}

#[inline]
pub fn now_ns() -> u64 {
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

#[inline]
pub fn ms(ns: u64) -> f64 {
    ns as f64 / 1_000_000.0
}
