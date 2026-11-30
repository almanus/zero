//! Live soak test of the WASAPI bridge (capture card -> output).
//!
//!     cargo run --release --example audio_bridge -- [options]
//!
//!   --secs N          run time (default 130)
//!   --input NAME      capture endpoint (default: auto, the card's own endpoint)
//!   --output NAME     render endpoint (default: system default)
//!   --video NAME      video device name used for auto input (default "UGREEN 15389")
//!   --volume V        0..1; default 0 = muted (counters are identical, nothing is heard)
//!   --margin MS       ring jitter margin (default from AudioTuning)
//!   --periods K       output fill target in output periods
//!   --legacy          IAudioClient::Initialize instead of IAudioClient3
//!   --delay-test      delay 0 -> 40 ms at 1/3 of the run, back to 0 at 2/3 (exercises resync)
//!   --fault-test      simulate an unplug (AUDCLNT_E_DEVICE_INVALIDATED) at 1/2 of the run
//!   --every S         stats line interval (default 10 s)
//!   --list            only list endpoints
#[cfg(windows)]
fn main() {
    use std::time::{Duration, Instant};
    use zero::core::config::AudioCfg;
    use zero::platform::AudioBackend;
    use zero::platform::windows::audio::{AudioBridge, AudioTuning};

    let args: Vec<String> = std::env::args().skip(1).collect();
    let val = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    let flag = |k: &str| args.iter().any(|a| a == k);

    println!("capture endpoints:");
    for d in AudioBridge::list_inputs() {
        println!("  {}", d.name);
    }
    println!("render endpoints:");
    for d in AudioBridge::list_outputs() {
        println!("  {}", d.name);
    }
    if flag("--list") {
        return;
    }

    let secs: f64 = val("--secs").and_then(|s| s.parse().ok()).unwrap_or(130.0);
    let every: f64 = val("--every").and_then(|s| s.parse().ok()).unwrap_or(10.0);
    let volume: f32 = val("--volume").and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let mut tuning = AudioTuning::from_env();
    if let Some(m) = val("--margin").and_then(|s| s.parse().ok()) {
        tuning.margin_ms = m;
    }
    if let Some(k) = val("--periods").and_then(|s| s.parse().ok()) {
        tuning.render_periods = k;
    }
    if flag("--legacy") {
        tuning.low_latency = false;
    }
    let cfg = AudioCfg {
        enabled: true,
        input: val("--input").unwrap_or_default(),
        output: val("--output").unwrap_or_default(),
        volume,
        muted: volume <= 0.0,
        av_offset_ms: 0,
    };
    let video = val("--video").unwrap_or_else(|| "UGREEN 15389".into());
    println!("tuning: {tuning:?}, volume {volume} (muted={})", cfg.muted);

    let t0 = Instant::now();
    let mut bridge = match AudioBridge::start_with(&cfg, &video, tuning) {
        Ok(b) => b,
        Err(e) => {
            println!("start FAILED: {e}");
            std::process::exit(1);
        }
    };
    println!("started in {:.1} ms", t0.elapsed().as_secs_f64() * 1e3);
    std::thread::sleep(Duration::from_millis(1500));
    let s = bridge.stats();
    println!("input : {:?}", s.input);
    println!("output: {:?}", s.output);
    println!("render fill target: {} frames, mmcss: {}", s.render_target_frames, s.mmcss);
    println!("latency_info: {}", bridge.latency_info());

    let delay_test = flag("--delay-test");
    let fault_test = flag("--fault-test");
    let mut faulted: Option<Instant> = None;
    let mut recovered = false;
    let (rate_t0, rate_in0, rate_out0) = (Instant::now(), s.frames_in, s.frames_out);
    let (mut lat_sum, mut lat_n) = (0.0f64, 0u32);
    let (mut d1, mut d2) = (false, false);
    let start = Instant::now();
    let mut next = every;
    let (mut avg_sum, mut avg_n, mut min_ring) = (0.0f64, 0u32, f32::MAX);
    let mut rms_max = -120.0f32;
    let mut peak_max = -120.0f32;
    let mut rms_sum = 0.0f64;
    while start.elapsed().as_secs_f64() < secs {
        std::thread::sleep(Duration::from_millis(250));
        let t = start.elapsed().as_secs_f64();
        let s = bridge.stats();
        if s.running {
            avg_sum += s.ring_avg_ms as f64;
            if s.delay_ms == 0 {
                lat_sum += s.ring_latency_ms as f64;
                lat_n += 1;
            }
            avg_n += 1;
            min_ring = min_ring.min(s.ring_min_ms);
            rms_max = rms_max.max(s.input_rms_dbfs);
            peak_max = peak_max.max(s.input_peak_dbfs);
            rms_sum += s.input_rms_dbfs as f64;
        }
        if delay_test && !d1 && t >= secs / 3.0 {
            d1 = true;
            bridge.set_delay_ms(40);
            println!("[{t:6.1}] set_delay_ms(40)");
        }
        if delay_test && !d2 && t >= secs * 2.0 / 3.0 {
            d2 = true;
            bridge.set_delay_ms(0);
            println!("[{t:6.1}] set_delay_ms(0)");
        }
        if fault_test && faulted.is_none() && t >= secs / 2.0 {
            faulted = Some(Instant::now());
            bridge.simulate_device_loss();
            println!("[{t:6.1}] simulate_device_loss()");
        }
        if let Some(f) = faulted {
            if !recovered && s.running && s.restarts > 0 {
                recovered = true;
                println!("[{t:6.1}] recovered after {:.2} s: {}", f.elapsed().as_secs_f64(), bridge.latency_info());
            } else if !recovered && !s.running {
                println!("[{t:6.1}] not running: {}", bridge.latency_info());
            }
        }
        if t >= next {
            next += every;
            println!(
                "[{t:6.1}] run={} under={} late_out={} over={} glitch={} resync={} restarts={} drift={:+.0}ppm (est {:+.0}) ring avg {:.2} ms lat {:.2} ms low {:.2} ms rms {:.1} peak {:.1} dBFS silent_pkts={} in/out frames {}/{}",
                s.running,
                s.underruns,
                s.output_late_writes,
                s.overruns,
                s.capture_glitches,
                s.resyncs,
                s.restarts,
                s.drift_ppm,
                s.drift_estimate_ppm,
                s.ring_avg_ms,
                s.ring_latency_ms,
                s.ring_min_ms,
                s.input_rms_dbfs,
                s.input_peak_dbfs,
                s.silent_packets,
                s.frames_in,
                s.frames_out
            );
        }
    }
    let s = bridge.stats();
    let elapsed = start.elapsed().as_secs_f64();
    let rate_dt = rate_t0.elapsed().as_secs_f64();
    let in_rate = (s.frames_in - rate_in0) as f64 / rate_dt;
    let out_rate = (s.frames_out - rate_out0) as f64 / rate_dt;
    println!("latency_info: {}", bridge.latency_info());
    bridge.stop();
    println!(
        "SUMMARY secs={elapsed:.0} margin={} margin_eff={:.1} periods={} in_period={}f out_period={}f fill={}f underruns={} late_out={} overruns={} glitches={} resyncs={} restarts={} drift_est={:+.0}ppm ring_avg={:.2}ms ring_lat={:.2}ms ring_low_min={:.2}ms rms_mean={:.1}dBFS rms_max={:.1}dBFS peak_max={:.1}dBFS silent_pkts={} in_rate_meas={:.1}Hz out_rate_meas={:.1}Hz meas_drift={:+.0}ppm",
        tuning.margin_ms,
        s.effective_margin_ms,
        tuning.render_periods,
        s.input.period_frames,
        s.output.period_frames,
        s.render_target_frames,
        s.underruns,
        s.output_late_writes,
        s.overruns,
        s.capture_glitches,
        s.resyncs,
        s.restarts,
        s.drift_estimate_ppm,
        if avg_n > 0 { avg_sum / avg_n as f64 } else { 0.0 },
        if lat_n > 0 { lat_sum / lat_n as f64 } else { 0.0 },
        if min_ring == f32::MAX { 0.0 } else { min_ring },
        if avg_n > 0 { rms_sum / avg_n as f64 } else { -120.0 },
        rms_max,
        peak_max,
        s.silent_packets,
        in_rate,
        out_rate,
        (in_rate / out_rate - 1.0) * 1e6,
    );
}

#[cfg(not(windows))]
fn main() {}
