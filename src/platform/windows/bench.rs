//! Headless tools: `--bench SECS [--mode KEY]` (capture timing benchmark) and
//! `--screenshot PATH` (save the first frame with a signal, then exit). No window.
use super::capture::{Capture, Frame};
use super::render::Renderer;
use super::screenshot::{self, Image};
use super::util::{self, ComGuard, Event};
use crate::core::clock;
use crate::core::config::Config;
use crate::core::modes::{self, DeviceInfo, VideoMode};
use crate::core::signal::{SignalDetector, SignalState};
use crate::platform::{CaptureBackend, CaptureSink, Options};
use std::sync::Arc;

/// Find the device + mode a CLI tool should use (CLI --mode, then the remembered mode).
pub fn resolve(opts: &Options, cfg: &Config) -> Result<(DeviceInfo, VideoMode), String> {
    let devs = Capture::list_devices();
    let dev = super::pick_device(&devs, &cfg.device).ok_or("No capture device found")?;
    let native = Capture::list_modes(&dev)?;
    let wanted = opts.mode.clone().or_else(|| (!cfg.device.mode.is_empty()).then(|| cfg.device.mode.clone()));
    if let Some(k) = &opts.mode {
        if !native.iter().any(|m| m.key().eq_ignore_ascii_case(k)) {
            let mut keys: Vec<String> = modes::dedupe(native.clone()).iter().map(|m| m.key()).collect();
            keys.truncate(40);
            return Err(format!("Mode {k} not offered by {}. Some valid keys: {}", dev.name, keys.join(", ")));
        }
    }
    let key = wanted.and_then(|k| native.iter().find(|m| m.key().eq_ignore_ascii_case(&k)).map(|m| m.key()));
    let i = modes::select_mode(&native, key.as_deref()).ok_or("Device reports no modes")?;
    Ok((dev, native[i].clone()))
}

fn pct(v: &mut [f64], p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() as f64 * p) as usize).min(v.len() - 1)]
}

fn mean(v: &[f64]) -> f64 {
    if v.is_empty() { 0.0 } else { v.iter().sum::<f64>() / v.len() as f64 }
}

fn stddev(v: &[f64]) -> f64 {
    if v.len() < 2 {
        return 0.0;
    }
    let m = mean(v);
    (v.iter().map(|x| (x - m).powi(2)).sum::<f64>() / v.len() as f64).sqrt()
}

fn copy_frame(f: &Frame, dst: &mut Vec<u8>) -> usize {
    let Ok(l) = f.lock() else { return 0 };
    let p0 = l.plane0();
    let mut n = p0.len();
    if dst.len() < n + p0.len() / 2 + 64 {
        dst.resize(n + p0.len() / 2 + 64, 0);
    }
    dst[..n].copy_from_slice(p0);
    if let Some(p1) = l.plane1() {
        dst[n..n + p1.len()].copy_from_slice(p1);
        n += p1.len();
    }
    n
}

pub fn run_bench(opts: &Options) -> i32 {
    let _com = ComGuard::init_mta();
    let secs = opts.bench_secs.unwrap_or(10).max(2);
    let cfg = Config::load();
    let (dev, mode) = match resolve(opts, &cfg) {
        Ok(v) => v,
        Err(e) => {
            println!("bench: {e}");
            return 1;
        }
    };
    let evt = Arc::new(Event::new_auto());
    let e2 = evt.clone();
    let sink: Arc<CaptureSink<Frame>> =
        Arc::new(CaptureSink::new(Box::new(move || e2.set()), SignalDetector::new(clock::now_ns(), &cfg.auto.no_signal_fingerprints)));
    let t_open = clock::now_ns();
    let cap = match Capture::open(&dev, &mode, sink.clone()) {
        Ok(c) => c,
        Err(e) => {
            println!("bench: open {} failed: {e}", mode.key());
            return 1;
        }
    };
    let open_ms = clock::ms(clock::now_ns() - t_open);
    let info = cap.info();
    println!(
        "bench: {} {} -> {:?} {}x{}{} (open {:.0} ms), warming up 1 s, measuring {} s...",
        dev.name,
        mode.key(),
        info.format,
        info.width,
        info.height,
        if cap.uses_decoder() { " via MJPEG decoder" } else { "" },
        open_ms,
        secs
    );
    let mut buf = vec![0u8; (mode.width * mode.height * 2) as usize + 4096];
    // Warm-up.
    let warm_end = clock::now_ns() + 1_000_000_000;
    while clock::now_ns() < warm_end {
        if evt.wait(100) {
            if let Some(f) = sink.mailbox.take() {
                copy_frame(&f, &mut buf);
            }
        }
    }
    let (mut intervals, mut ages, mut wakes, mut copies) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut last_seq, mut last_arrival, mut missed, mut frames, mut bytes) = (0u64, 0u64, 0u64, 0u64, 0usize);
    let nominal = mode.frame_interval_ns() as f64 / 1e6;
    let cpu0 = util::process_cpu_ns();
    let t0 = clock::now_ns();
    let end = t0 + secs as u64 * 1_000_000_000;
    while clock::now_ns() < end {
        if !evt.wait(200) {
            continue;
        }
        while let Some(f) = sink.mailbox.take() {
            let now = clock::now_ns();
            frames += 1;
            wakes.push(clock::ms(now.saturating_sub(f.arrival_ns)));
            if let Some(a) = f.device_age_ns {
                ages.push(clock::ms(a));
            }
            if last_seq != 0 {
                if f.seq == last_seq + 1 {
                    intervals.push(clock::ms(f.arrival_ns - last_arrival));
                } else {
                    missed += f.seq.saturating_sub(last_seq + 1);
                }
            }
            last_seq = f.seq;
            last_arrival = f.arrival_ns;
            let c0 = clock::now_ns();
            bytes = copy_frame(&f, &mut buf);
            copies.push(clock::ms(clock::now_ns() - c0));
        }
        for e in sink.take_events() {
            println!("bench: capture event {e:?}");
        }
    }
    let wall = (clock::now_ns() - t0) as f64 / 1e9;
    let cpu = (util::process_cpu_ns() - cpu0) as f64 / 1e9;
    let state = sink.signal.lock().map(|d| d.state(clock::now_ns()).0).unwrap_or(SignalState::Unknown);
    let late = intervals.iter().filter(|&&x| x > nominal * 1.5).count();
    let (imin, imax) = (intervals.iter().cloned().fold(f64::MAX, f64::min), intervals.iter().cloned().fold(0.0, f64::max));
    let ts = cap.timestamp_source();
    drop(cap);
    println!("bench: RESULT {}", mode.key());
    println!("  frames          {} in {:.1} s = {:.2} fps (nominal {:.2}), missed by consumer {}, signal {:?}", frames, wall, frames as f64 / wall, mode.fps(), missed, state);
    println!(
        "  interval        avg {:.3} ms, jitter (sd) {:.3} ms, min {:.3}, max {:.3}, late(>1.5x) {}",
        mean(&intervals),
        stddev(&intervals),
        if intervals.is_empty() { 0.0 } else { imin },
        imax,
        late
    );
    if ages.is_empty() {
        println!("  os-capture      n/a (timestamp source: {})", ts.name());
    } else {
        let a = mean(&ages);
        println!(
            "  os-capture      avg {:.3} ms, p50 {:.3}, p99 {:.3}, max {:.3}  [device timestamp -> callback; source: {}]",
            a,
            pct(&mut ages.clone(), 0.5),
            pct(&mut ages.clone(), 0.99),
            pct(&mut ages, 1.0),
            ts.name()
        );
    }
    println!("  callback->take  avg {:.3} ms, p99 {:.3} ms", mean(&wakes), pct(&mut wakes, 0.99));
    println!("  lock+memcpy     avg {:.3} ms, p99 {:.3} ms ({:.2} MB/frame)", mean(&copies), pct(&mut copies.clone(), 0.99), bytes as f64 / 1e6);
    println!("  process CPU     {:.1}% of one core ({:.1}% of {} logical CPUs)", cpu / wall * 100.0, cpu / wall * 100.0 / util::cpu_count() as f64, util::cpu_count());
    println!(
        "TABLE | {:<22} | {:>6.2} fps | int {:>6.3} sd {:>5.3} ms | late {:>3} | os-cap {} ms | lock+copy {:>5.3} ms | cpu {:>5.1}% core |",
        mode.key(),
        frames as f64 / wall,
        mean(&intervals),
        stddev(&intervals),
        late,
        if ages.is_empty() { "  n/a ".to_string() } else { format!("{:>6.3}", mean(&ages)) },
        mean(&copies),
        cpu / wall * 100.0
    );
    0
}

/// `--screenshot PATH`: open the capture headless, wait for a frame whose probe says the
/// signal is Present, render it at native resolution and save it as PNG.
pub fn run_screenshot(opts: &Options, path: &str) -> i32 {
    let _com = ComGuard::init_mta();
    let cfg = Config::load();
    let (dev, mode) = match resolve(opts, &cfg) {
        Ok(v) => v,
        Err(e) => {
            println!("screenshot: {e}");
            return 1;
        }
    };
    let mut renderer = match Renderer::new(None) {
        Ok(r) => r,
        Err(e) => {
            println!("screenshot: D3D11 init failed: {e}");
            return 1;
        }
    };
    let evt = Arc::new(Event::new_auto());
    let e2 = evt.clone();
    let sink: Arc<CaptureSink<Frame>> =
        Arc::new(CaptureSink::new(Box::new(move || e2.set()), SignalDetector::new(clock::now_ns(), &cfg.auto.no_signal_fingerprints)));
    let cap = match Capture::open(&dev, &mode, sink.clone()) {
        Ok(c) => c,
        Err(e) => {
            println!("screenshot: open {} failed: {e}", mode.key());
            return 1;
        }
    };
    println!("screenshot: {} {}, waiting for a frame with signal (max 15 s)...", dev.name, mode.key());
    let deadline = clock::now_ns() + 15_000_000_000;
    let mut last_state = SignalState::Unknown;
    while clock::now_ns() < deadline {
        if !evt.wait(250) {
            continue;
        }
        if let Some(e) = sink.take_events().into_iter().next() {
            println!("screenshot: capture failed: {e:?}");
            return 1;
        }
        let state = sink.signal.lock().map(|d| d.state(clock::now_ns()).0).unwrap_or(SignalState::Unknown);
        last_state = state;
        if state != SignalState::Present {
            continue;
        }
        let Some(f) = sink.mailbox.take() else { continue };
        let r = renderer.upload(&f).and_then(|_| renderer.snapshot_bgra(cfg.video.range));
        drop(f);
        drop(cap);
        return match r {
            Ok((w, h, bgra)) => {
                let img = Image { width: w, height: h, bgra };
                match screenshot::save_png(&img, std::path::Path::new(path)) {
                    Ok(()) => {
                        println!("screenshot: saved {path} ({})", screenshot::describe(&img));
                        0
                    }
                    Err(e) => {
                        println!("screenshot: save failed: {e}");
                        1
                    }
                }
            }
            Err(e) => {
                println!("screenshot: render failed: {e}");
                1
            }
        };
    }
    println!("screenshot: no frame with signal within 15 s (last state {last_state:?})");
    2
}
