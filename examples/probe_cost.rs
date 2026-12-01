//! Measures the signal probe cost on a cold 1080p YUY2 buffer (cache flushed between runs).
use std::time::Instant;
use zero::core::signal::probe_packed422;
fn main() {
    let (w, h) = (1920usize, 1080usize);
    let mut frames: Vec<Vec<u8>> = (0..8).map(|k| (0..w * 2 * h).map(|i| ((i * 31 + k * 7) % 251) as u8).collect()).collect();
    let mut flush = vec![0u8; 64 << 20];
    let mut times = Vec::new();
    for r in 0..40 {
        for (i, b) in flush.iter_mut().enumerate().step_by(64) { *b = (i + r) as u8; }
        let f = &mut frames[r % 8];
        f[r] ^= 1;
        let t = Instant::now();
        let p = probe_packed422(f, w * 2, w, h, 0);
        times.push(t.elapsed().as_secs_f64() * 1e6);
        std::hint::black_box(p);
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!("probe 1080p YUY2 cold: median {:.1} us, p90 {:.1} us, max {:.1} us", times[20], times[36], times[39]);
}
