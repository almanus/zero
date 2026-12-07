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

/// Open the device a CLI tool should use (CLI --mode, then the remembered mode) with a single
/// device activation (modes are read from that same activation).
pub fn open_cli(opts: &Options, cfg: &Config, sink: Arc<CaptureSink<Frame>>) -> Result<(Capture, DeviceInfo, VideoMode), String> {
    let devs = Capture::list_devices();
    let dev = super::pick_device(&devs, &cfg.device).ok_or("No capture device found")?;
    let wanted = opts.mode.clone().or_else(|| (!cfg.device.mode.is_empty()).then(|| cfg.device.mode.clone()));
    let strict = opts.mode.is_some();
    let name = dev.name.clone();
    let cap = Capture::open_with(&dev, sink, &|native: &[VideoMode]| {
        if let Some(k) = &wanted {
            if let Some(i) = native.iter().position(|m| m.key().eq_ignore_ascii_case(k)) {
                return Ok(i);
            }
            if strict {
                let mut keys: Vec<String> = modes::dedupe(native.to_vec()).iter().map(|m| m.key()).collect();
                keys.truncate(40);
                return Err(format!("Mode {k} not offered by {name}. Some valid keys: {}", keys.join(", ")));
            }
        }
        modes::select_mode(native, None).ok_or_else(|| "Device reports no modes".to_string())
    })?;
    let mode = cap.mode().clone();
    Ok((cap, dev, mode))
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
    let evt = Arc::new(Event::new_auto());
    let e2 = evt.clone();
    let sink: Arc<CaptureSink<Frame>> =
        Arc::new(CaptureSink::new(Box::new(move || e2.set()), SignalDetector::new(clock::now_ns(), &cfg.auto.no_signal_fingerprints)));
    let t_open = clock::now_ns();
    let (cap, dev, mode) = match open_cli(opts, &cfg, sink.clone()) {
        Ok(v) => v,
        Err(e) => {
            crate::zlog!("bench: open failed: {e}");
            return 1;
        }
    };
    let open_ms = clock::ms(clock::now_ns() - t_open);
    let info = cap.info();
    crate::zlog!(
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
    let (mut polls, mut present_polls, mut sd_min, mut sd_max, mut next_poll) = (0u32, 0u32, f32::MAX, 0f32, t0);
    while clock::now_ns() < end {
        let pn = clock::now_ns();
        if pn >= next_poll {
            next_poll = pn + 250_000_000;
            if let Ok(d) = sink.signal.lock() {
                polls += 1;
                present_polls += (d.state(pn).0 == SignalState::Present) as u32;
                if let Some(p) = d.last_probe() {
                    sd_min = sd_min.min(p.stddev);
                    sd_max = sd_max.max(p.stddev);
                }
            }
        }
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
            crate::zlog!("bench: capture event {e:?}");
        }
    }
    let wall = (clock::now_ns() - t0) as f64 / 1e9;
    let cpu = (util::process_cpu_ns() - cpu0) as f64 / 1e9;
    let state = sink.signal.lock().map(|d| d.state(clock::now_ns()).0).unwrap_or(SignalState::Unknown);
    let late = intervals.iter().filter(|&&x| x > nominal * 1.5).count();
    let (imin, imax) = (intervals.iter().cloned().fold(f64::MAX, f64::min), intervals.iter().cloned().fold(0.0, f64::max));
    let ts = cap.timestamp_source();
    drop(cap);
    crate::zlog!("bench: RESULT {}", mode.key());
    crate::zlog!("  frames          {} in {:.1} s = {:.2} fps (nominal {:.2}), missed by consumer {}, signal {:?}", frames, wall, frames as f64 / wall, mode.fps(), missed, state);
    crate::zlog!("  signal polls    Present in {present_polls}/{polls} (4 Hz), probe luma stddev {:.2}..{:.2} (uniform threshold 3.0)", if sd_min == f32::MAX { 0.0 } else { sd_min }, sd_max);
    crate::zlog!(
        "  interval        avg {:.3} ms, jitter (sd) {:.3} ms, min {:.3}, max {:.3}, late(>1.5x) {}",
        mean(&intervals),
        stddev(&intervals),
        if intervals.is_empty() { 0.0 } else { imin },
        imax,
        late
    );
    if ages.is_empty() {
        crate::zlog!("  os-capture      n/a (timestamp source: {})", ts.name());
    } else {
        let a = mean(&ages);
        crate::zlog!(
            "  os-capture      avg {:.3} ms, p50 {:.3}, p99 {:.3}, max {:.3}  [device timestamp -> callback; source: {}]",
            a,
            pct(&mut ages.clone(), 0.5),
            pct(&mut ages.clone(), 0.99),
            pct(&mut ages, 1.0),
            ts.name()
        );
    }
    crate::zlog!("  callback->take  avg {:.3} ms, p99 {:.3} ms", mean(&wakes), pct(&mut wakes, 0.99));
    crate::zlog!("  lock+memcpy     avg {:.3} ms, p99 {:.3} ms ({:.2} MB/frame)", mean(&copies), pct(&mut copies.clone(), 0.99), bytes as f64 / 1e6);
    crate::zlog!("  process CPU     {:.1}% of one core ({:.1}% of {} logical CPUs)", cpu / wall * 100.0, cpu / wall * 100.0 / util::cpu_count() as f64, util::cpu_count());
    crate::zlog!(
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
    let mut renderer = match Renderer::new(None) {
        Ok(r) => r,
        Err(e) => {
            crate::zlog!("screenshot: D3D11 init failed: {e}");
            return 1;
        }
    };
    let evt = Arc::new(Event::new_auto());
    let e2 = evt.clone();
    let sink: Arc<CaptureSink<Frame>> =
        Arc::new(CaptureSink::new(Box::new(move || e2.set()), SignalDetector::new(clock::now_ns(), &cfg.auto.no_signal_fingerprints)));
    let (cap, dev, mode) = match open_cli(opts, &cfg, sink.clone()) {
        Ok(v) => v,
        Err(e) => {
            crate::zlog!("screenshot: open failed: {e}");
            return 1;
        }
    };
    crate::zlog!("screenshot: {} {}, waiting for a frame with signal (max 15 s)...", dev.name, mode.key());
    let start_ns = clock::now_ns();
    let deadline = start_ns + 15_000_000_000;
    let mut last_state = (SignalState::Unknown, None);
    let mut last_probe = None;
    let save = |renderer: &mut Renderer, f: &Frame| -> Result<String, String> {
        if let Ok(d) = sink.signal.lock() {
            renderer.set_auto_full_range(d.full_range_detected());
        }
        let (w, h, bgra) = renderer.upload(f).and_then(|_| renderer.snapshot_bgra(cfg.video.range)).map_err(|e| util::hr_text(&e))?;
        let img = Image { width: w, height: h, bgra };
        screenshot::save_png(&img, std::path::Path::new(path))?;
        Ok(screenshot::describe(&img))
    };
    while clock::now_ns() < deadline {
        if !evt.wait(250) {
            continue;
        }
        if let Some(e) = sink.take_events().into_iter().next() {
            crate::zlog!("screenshot: capture failed: {e:?}");
            return 1;
        }
        let (state, probe) = sink.signal.lock().map(|d| (d.state(clock::now_ns()), d.last_probe())).unwrap_or(((SignalState::Unknown, None), None));
        last_state = state;
        last_probe = probe;
        // A real picture is enough for a screenshot: Present (moving), or a static picture that
        // is not uniform and not the card's known "no signal" screen (Unknown + content),
        // once the start-up frames have settled.
        let settled = clock::now_ns() > start_ns + 2_000_000_000;
        let real_static = state.0 == SignalState::Unknown && settled && probe.is_some_and(|p| p.stddev >= 3.0);
        if state.0 != SignalState::Present && !real_static {
            continue;
        }
        let Some(f) = sink.mailbox.take() else { continue };
        let r = save(&mut renderer, &f);
        drop(f);
        drop(cap);
        return match r {
            Ok(d) => {
                crate::zlog!("screenshot: saved {path} ({d})");
                0
            }
            Err(e) => {
                crate::zlog!("screenshot: failed: {e}");
                1
            }
        };
    }
    // No signal: still save the newest frame (if any) so the user can see what the card shows.
    crate::zlog!("screenshot: no frame with signal within 15 s (state {:?}, reason {:?}, probe {:?})", last_state.0, last_state.1, last_probe);
    if let Some(f) = sink.mailbox.take() {
        match save(&mut renderer, &f) {
            Ok(d) => crate::zlog!("screenshot: saved the last (no-signal) frame anyway: {path} ({d})"),
            Err(e) => crate::zlog!("screenshot: failed: {e}"),
        }
    }
    2
}
