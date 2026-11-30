//! Pipeline statistics for the overlay and the latency log.
//!
//! Capture side only touches atomics. The render thread records presents under an
//! uncontended mutex (one lock per presented frame, ~20 ns). A 1-second window is rolled
//! into a snapshot that the overlay reads.
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// Timing for one presented frame. All values from `core::clock::now_ns()` except
/// `device_age_ns`, which the platform computes from the driver's capture timestamp.
#[derive(Clone, Copy, Debug, Default)]
pub struct PresentTiming {
    /// When the capture callback received the frame.
    pub arrival_ns: u64,
    /// When the GPU upload (Map/memcpy or texture wrap) finished.
    pub upload_done_ns: u64,
    /// When Present() returned.
    pub present_ns: u64,
    /// Driver capture timestamp -> arrival, if the platform provides one.
    pub device_age_ns: Option<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct StatsSnapshot {
    pub fps_in: f64,
    pub fps_out: f64,
    /// Frames the renderer never showed because a newer one replaced them.
    pub dropped_total: u64,
    /// Frames that arrived later than 1.5x the nominal interval (capture hiccups).
    pub late_total: u64,
    /// Arrival -> Present() returned.
    pub pipe_avg_ms: f64,
    pub pipe_p99_ms: f64,
    pub pipe_max_ms: f64,
    /// Arrival -> upload done.
    pub upload_avg_ms: f64,
    /// Driver timestamp -> arrival (OS capture stack time), if known.
    pub device_age_avg_ms: Option<f64>,
    /// Frame-interval jitter (stddev of arrival deltas), ms.
    pub jitter_ms: f64,
    pub frames_in_total: u64,
    pub frames_out_total: u64,
}

pub struct Stats {
    pub frames_in: AtomicU64,
    pub frames_dropped: AtomicU64,
    pub frames_late: AtomicU64,
    last_arrival_ns: AtomicU64,
    nominal_interval_ns: AtomicU64,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    window_start_ns: u64,
    frames_in_at_start: u64,
    presents: u64,
    frames_out_total: u64,
    pipe_us: Vec<u32>,
    upload_us: Vec<u32>,
    dev_us: Vec<u32>,
    arrival_deltas_us: Vec<u32>,
    last_present_arrival: u64,
    snap: StatsSnapshot,
}

impl Default for Stats {
    fn default() -> Self {
        Self::new()
    }
}

impl Stats {
    pub fn new() -> Stats {
        Stats {
            frames_in: AtomicU64::new(0),
            frames_dropped: AtomicU64::new(0),
            frames_late: AtomicU64::new(0),
            last_arrival_ns: AtomicU64::new(0),
            nominal_interval_ns: AtomicU64::new(16_666_667),
            inner: Mutex::new(Inner::default()),
        }
    }

    pub fn reset(&self, nominal_interval_ns: u64) {
        self.frames_in.store(0, Ordering::Relaxed);
        self.frames_dropped.store(0, Ordering::Relaxed);
        self.frames_late.store(0, Ordering::Relaxed);
        self.last_arrival_ns.store(0, Ordering::Relaxed);
        self.nominal_interval_ns.store(nominal_interval_ns.max(1), Ordering::Relaxed);
        *self.inner.lock().unwrap() = Inner::default();
    }

    /// Call from the capture callback. `replaced` = the mailbox dropped an unconsumed frame.
    #[inline]
    pub fn on_arrival(&self, now_ns: u64, replaced: bool) {
        self.frames_in.fetch_add(1, Ordering::Relaxed);
        if replaced {
            self.frames_dropped.fetch_add(1, Ordering::Relaxed);
        }
        let prev = self.last_arrival_ns.swap(now_ns, Ordering::Relaxed);
        if prev != 0 {
            let nominal = self.nominal_interval_ns.load(Ordering::Relaxed);
            if now_ns.saturating_sub(prev) > nominal * 3 / 2 {
                self.frames_late.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Call from the render thread right after Present() returns.
    pub fn on_present(&self, t: PresentTiming) {
        let mut g = self.inner.lock().unwrap();
        if g.window_start_ns == 0 {
            g.window_start_ns = t.present_ns;
            g.frames_in_at_start = self.frames_in.load(Ordering::Relaxed);
        }
        g.presents += 1;
        g.frames_out_total += 1;
        let us = |ns: u64| (ns / 1000).min(u32::MAX as u64) as u32;
        g.pipe_us.push(us(t.present_ns.saturating_sub(t.arrival_ns)));
        g.upload_us.push(us(t.upload_done_ns.saturating_sub(t.arrival_ns)));
        if let Some(d) = t.device_age_ns {
            g.dev_us.push(us(d));
        }
        if g.last_present_arrival != 0 && t.arrival_ns > g.last_present_arrival {
            let d = us(t.arrival_ns - g.last_present_arrival);
            g.arrival_deltas_us.push(d);
        }
        g.last_present_arrival = t.arrival_ns;
        let elapsed = t.present_ns.saturating_sub(g.window_start_ns);
        if elapsed >= 1_000_000_000 {
            let secs = elapsed as f64 / 1e9;
            let fin = self.frames_in.load(Ordering::Relaxed);
            let avg = |v: &Vec<u32>| if v.is_empty() { 0.0 } else { v.iter().map(|&x| x as f64).sum::<f64>() / v.len() as f64 / 1000.0 };
            let mut sorted = g.pipe_us.clone();
            sorted.sort_unstable();
            let p99 = sorted.get(((sorted.len() as f64 * 0.99) as usize).min(sorted.len().saturating_sub(1))).copied().unwrap_or(0);
            let jitter = {
                let d = &g.arrival_deltas_us;
                if d.len() < 2 {
                    0.0
                } else {
                    let m = d.iter().map(|&x| x as f64).sum::<f64>() / d.len() as f64;
                    (d.iter().map(|&x| (x as f64 - m).powi(2)).sum::<f64>() / d.len() as f64).sqrt() / 1000.0
                }
            };
            let snap = StatsSnapshot {
                fps_in: (fin - g.frames_in_at_start) as f64 / secs,
                fps_out: g.presents as f64 / secs,
                dropped_total: self.frames_dropped.load(Ordering::Relaxed),
                late_total: self.frames_late.load(Ordering::Relaxed),
                pipe_avg_ms: avg(&g.pipe_us),
                pipe_p99_ms: p99 as f64 / 1000.0,
                pipe_max_ms: sorted.last().copied().unwrap_or(0) as f64 / 1000.0,
                upload_avg_ms: avg(&g.upload_us),
                device_age_avg_ms: if g.dev_us.is_empty() { None } else { Some(avg(&g.dev_us)) },
                jitter_ms: jitter,
                frames_in_total: fin,
                frames_out_total: g.frames_out_total,
            };
            g.snap = snap;
            g.window_start_ns = t.present_ns;
            g.frames_in_at_start = fin;
            g.presents = 0;
            g.pipe_us.clear();
            g.upload_us.clear();
            g.dev_us.clear();
            g.arrival_deltas_us.clear();
        }
    }

    pub fn snapshot(&self) -> StatsSnapshot {
        self.inner.lock().unwrap().snap.clone()
    }

    /// One-line summary for logs / --bench output.
    pub fn summary_line(&self) -> String {
        let s = self.snapshot();
        format!(
            "in {:.1} fps | out {:.1} fps | pipe avg {:.2} p99 {:.2} max {:.2} ms | upload {:.2} ms | os-capture {} | jitter {:.2} ms | dropped {} late {}",
            s.fps_in,
            s.fps_out,
            s.pipe_avg_ms,
            s.pipe_p99_ms,
            s.pipe_max_ms,
            s.upload_avg_ms,
            s.device_age_avg_ms.map(|v| format!("{v:.2} ms")).unwrap_or_else(|| "n/a".into()),
            s.jitter_ms,
            s.dropped_total,
            s.late_total
        )
    }
}
