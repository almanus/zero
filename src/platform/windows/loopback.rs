//! `Zero --loopback`: measure the capture chain's real latency with an HDMI loopback.
//!
//! Setup: the PC's GPU HDMI output is connected to the capture card's input (instead of the
//! console), and Windows extends the desktop onto it. Zero then:
//!
//! 1. finds that display (first non-primary output) and switches it to 1920x1080 @ 60 Hz for the
//!    duration of the test (temporary mode change, restored afterwards),
//! 2. shows a borderless window there whose swap chain flips between black and white, presenting
//!    right after vblank with tearing allowed so the new picture is the next HDMI frame,
//! 3. captures the card in each mode and timestamps the first captured frame that shows the new
//!    colour.
//!
//! Result = time from "the HDMI frame carrying the change starts leaving the GPU" (vblank) to
//! "Zero has the complete captured frame" (capture callback): the card + USB + Windows capture
//! stack, exactly what a console's frame goes through before Zero can draw it. Zero's own
//! pipeline (~1.2 ms, LATENCY.md) and the PC monitor's scan-out come on top.
use super::bench::open_cli;
use super::capture::{Capture, Frame};
use super::util::{self, ComGuard, Event, TimerResolution};
use crate::core::clock;
use crate::core::config::Config;
use crate::core::modes::PixelFormat;
use crate::core::signal::SignalDetector;
use crate::platform::{CaptureBackend, CaptureSink, Options};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{
    CDS_FULLSCREEN, CDS_TYPE, ChangeDisplaySettingsExW, DEVMODEW, DISP_CHANGE_SUCCESSFUL, DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH,
    ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW, MONITORINFO,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, PCWSTR, w};

const DEFAULT_MODES: &[&str] = &["1920x1080@60:YUY2", "1920x1080@60:NV12", "1920x1080@60:MJPEG", "2560x1440@30:YUY2"];

struct OutputInfo {
    adapter: IDXGIAdapter1,
    output: IDXGIOutput,
    device_name: Vec<u16>,
    rect: RECT,
    primary: bool,
}

fn outputs() -> windows::core::Result<Vec<OutputInfo>> {
    let mut out = Vec::new();
    unsafe {
        let f: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut a = 0;
        while let Ok(adapter) = f.EnumAdapters1(a) {
            let mut o = 0;
            while let Ok(output) = adapter.EnumOutputs(o) {
                let d = output.GetDesc()?;
                let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
                let primary = GetMonitorInfoW(d.Monitor, &mut mi).as_bool() && (mi.dwFlags & 1) != 0;
                let len = d.DeviceName.iter().position(|&c| c == 0).unwrap_or(32);
                let mut name = d.DeviceName[..len].to_vec();
                name.push(0);
                out.push(OutputInfo { adapter: adapter.clone(), output, device_name: name, rect: d.DesktopCoordinates, primary });
                o += 1;
            }
            a += 1;
        }
    }
    Ok(out)
}

/// Temporary display-mode change, restored on drop.
struct ModeGuard(Vec<u16>);
impl Drop for ModeGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = ChangeDisplaySettingsExW(PCWSTR(self.0.as_ptr()), None, None, CDS_TYPE(0), None);
        }
    }
}

fn set_1080p60(name: &[u16]) -> Option<ModeGuard> {
    unsafe {
        let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
        if !EnumDisplaySettingsW(PCWSTR(name.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm).as_bool() {
            return None;
        }
        println!("  card display is {}x{} @ {} Hz", dm.dmPelsWidth, dm.dmPelsHeight, dm.dmDisplayFrequency);
        if dm.dmPelsWidth == 1920 && dm.dmPelsHeight == 1080 && dm.dmDisplayFrequency == 60 {
            return Some(ModeGuard(name.to_vec()));
        }
        dm.dmPelsWidth = 1920;
        dm.dmPelsHeight = 1080;
        dm.dmDisplayFrequency = 60;
        dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
        let r = ChangeDisplaySettingsExW(PCWSTR(name.as_ptr()), Some(&dm), None, CDS_FULLSCREEN, None);
        if r == DISP_CHANGE_SUCCESSFUL {
            println!("  switched it to 1920x1080 @ 60 Hz for the test (restored afterwards)");
            std::thread::sleep(std::time::Duration::from_millis(1500));
            Some(ModeGuard(name.to_vec()))
        } else {
            println!("  could not switch it to 1080p60 (code {}); testing at the current mode", r.0);
            None
        }
    }
}

extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(h, m, w, l) }
}

fn pump() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

struct Pattern {
    hwnd: HWND,
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    sc: IDXGISwapChain1,
    output: IDXGIOutput,
}

impl Pattern {
    fn new(o: &OutputInfo) -> windows::core::Result<Pattern> {
        unsafe {
            let hinst = GetModuleHandleW(None)?;
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: hinst.into(),
                lpszClassName: w!("ZeroLoopbackPattern"),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                ..Default::default()
            };
            RegisterClassExW(&wc);
            // Re-read the rectangle: it can move after the mode change.
            let r = o.output.GetDesc()?.DesktopCoordinates;
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("ZeroLoopbackPattern"),
                w!("Zero loopback pattern"),
                WS_POPUP | WS_VISIBLE,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                None,
                None,
                Some(hinst.into()),
                None,
            )?;
            let adapter: IDXGIAdapter = o.adapter.cast()?;
            let mut dev = None;
            let mut ctx = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )?;
            let dev = dev.unwrap();
            let ctx = ctx.unwrap();
            let factory: IDXGIFactory2 = adapter.GetParent()?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: (r.right - r.left) as u32,
                Height: (r.bottom - r.top) as u32,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_NONE,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32,
            };
            let sc = factory.CreateSwapChainForHwnd(&dev, hwnd, &desc, None, None)?;
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER | DXGI_MWA_NO_WINDOW_CHANGES);
            Ok(Pattern { hwnd, dev, ctx, sc, output: o.output.clone() })
        }
    }

    /// Wait for vblank on the card output, then present `white` immediately (tearing allowed).
    /// Returns (vblank time, Present-returned time).
    fn flip(&self, white: bool) -> (u64, u64) {
        unsafe {
            let _ = self.output.WaitForVBlank();
            let t_vb = clock::now_ns();
            if let Ok(bb) = self.sc.GetBuffer::<ID3D11Texture2D>(0) {
                let mut rtv = None;
                if self.dev.CreateRenderTargetView(&bb, None, Some(&mut rtv)).is_ok() {
                    let rtv = rtv.unwrap();
                    let c = if white { [1.0, 1.0, 1.0, 1.0] } else { [0.0, 0.0, 0.0, 1.0] };
                    self.ctx.ClearRenderTargetView(&rtv, &c);
                }
            }
            let _ = self.sc.Present(0, DXGI_PRESENT_ALLOW_TEARING);
            (t_vb, clock::now_ns())
        }
    }

    /// Colour test pattern: row 1 = 100% bars (W Y C G M R B K), row 2 = 16-step grey ramp,
    /// row 3 = 75% bars. Uses ClearView rectangles (no shaders needed).
    fn show_colour_pattern(&self) {
        unsafe {
            let Ok(ctx1) = self.ctx.cast::<ID3D11DeviceContext1>() else { return };
            let Ok(bb) = self.sc.GetBuffer::<ID3D11Texture2D>(0) else { return };
            let mut rtv = None;
            if self.dev.CreateRenderTargetView(&bb, None, Some(&mut rtv)).is_err() {
                return;
            }
            let rtv = rtv.unwrap();
            let mut d = D3D11_TEXTURE2D_DESC::default();
            bb.GetDesc(&mut d);
            let (w, h) = (d.Width as i32, d.Height as i32);
            self.ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]);
            for (row, level) in [(0, 1.0f32), (2, 0.75f32)] {
                for (i, (r, g, b)) in colour_bars().iter().enumerate() {
                    let rect = RECT { left: i as i32 * w / 8, top: row * h / 3, right: (i as i32 + 1) * w / 8, bottom: (row + 1) * h / 3 };
                    ctx1.ClearView(&rtv, &[r * level, g * level, b * level, 1.0], Some(&[rect]));
                }
            }
            for i in 0..16 {
                let v = (i * 17) as f32 / 255.0;
                let rect = RECT { left: i * w / 16, top: h / 3, right: (i + 1) * w / 16, bottom: 2 * h / 3 };
                ctx1.ClearView(&rtv, &[v, v, v, 1.0], Some(&[rect]));
            }
            let _ = self.sc.Present(0, DXGI_PRESENT_ALLOW_TEARING);
        }
    }

    fn presentation_mode(&self) -> String {
        let Ok(m) = self.sc.cast::<IDXGISwapChainMedia>() else { return "unknown".into() };
        let mut st = DXGI_FRAME_STATISTICS_MEDIA::default();
        match unsafe { m.GetFrameStatisticsMedia(&mut st) } {
            Ok(()) => match st.CompositionMode {
                DXGI_FRAME_PRESENTATION_MODE_COMPOSED => "composed by DWM (adds up to one frame!)".into(),
                DXGI_FRAME_PRESENTATION_MODE_OVERLAY => "hardware overlay".into(),
                DXGI_FRAME_PRESENTATION_MODE_NONE => "independent flip".into(),
                other => format!("mode {}", other.0),
            },
            Err(e) => format!("n/a ({:#010x})", e.code().0 as u32),
        }
    }
}

impl Drop for Pattern {
    fn drop(&mut self) {
        unsafe {
            self.ctx.ClearState();
            self.ctx.Flush();
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

fn colour_bars() -> [(f32, f32, f32); 8] {
    [(1.0, 1.0, 1.0), (1.0, 1.0, 0.0), (0.0, 1.0, 1.0), (0.0, 1.0, 0.0), (1.0, 0.0, 1.0), (1.0, 0.0, 0.0), (0.0, 0.0, 1.0), (0.0, 0.0, 0.0)]
}

/// Mean luma of a 32x18 grid over the central half of the frame.
fn center_luma(f: &Frame) -> Option<f32> {
    let l = f.lock().ok()?;
    let p = l.plane0();
    let (w, h) = (f.info.width as usize, f.info.height as usize);
    let (step, off) = match f.info.format {
        PixelFormat::Yuy2 => (2, 0),
        PixelFormat::Uyvy => (2, 1),
        PixelFormat::Nv12 => (1, 0),
        _ => return None,
    };
    let mut sum = 0u32;
    let mut n = 0u32;
    for gy in 0..18 {
        let y = h / 4 + gy * (h / 2) / 18;
        for gx in 0..32 {
            let x = w / 4 + gx * (w / 2) / 32;
            if let Some(&v) = p.get(y * l.pitch + x * step + off) {
                sum += v as u32;
                n += 1;
            }
        }
    }
    (n > 0).then(|| sum as f32 / n as f32)
}

struct Sample {
    arrival: u64,
    luma: f32,
}

struct Transition {
    t_vb: u64,
    t_present: u64,
    white: bool,
}

struct ModeResult {
    key: String,
    lat_ms: Vec<f64>,
    misses: usize,
    pres_mode: String,
}

fn pct(v: &[f64], p: f64) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap());
    s[((s.len() as f64 - 1.0) * p).round() as usize]
}

fn run_mode(pat: &Pattern, opts: &Options, cfg: &Config, key: &str, trials: u32) -> Result<ModeResult, String> {
    let evt = Arc::new(Event::new_auto());
    let e2 = evt.clone();
    let sink = Arc::new(CaptureSink::new(Box::new(move || e2.set()), SignalDetector::new(clock::now_ns(), &[])));
    let mut o = opts.clone();
    o.mode = Some(key.to_string());
    let (mut cap, _dev, mode): (Capture, _, _) = open_cli(&o, cfg, sink.clone())?;
    sink.stats.reset(mode.frame_interval_ns());

    let samples = Arc::new(Mutex::new(Vec::<Sample>::with_capacity(4096)));
    let stop = Arc::new(AtomicBool::new(false));
    let consumer = {
        let (sink, samples, stop, evt) = (sink.clone(), samples.clone(), stop.clone(), evt.clone());
        std::thread::spawn(move || {
            util::boost_current_thread("Games", windows::Win32::System::Threading::THREAD_PRIORITY_HIGHEST);
            while !stop.load(Ordering::Acquire) {
                evt.wait(50);
                while let Some(f) = sink.mailbox.take() {
                    if let Some(l) = center_luma(&f) {
                        samples.lock().unwrap().push(Sample { arrival: f.arrival_ns, luma: l });
                    }
                }
            }
        })
    };

    // Warm up: black for ~1.5 s so the stream settles and the window reaches independent flip.
    for _ in 0..90 {
        pump();
        pat.flip(false);
    }
    let pres_mode = pat.presentation_mode();

    let mut rng: u64 = 0x9E3779B97F4A7C15 ^ clock::now_ns();
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let mut transitions = Vec::with_capacity(trials as usize);
    let mut white = false;
    for _ in 0..trials {
        // Hold the current colour 12..24 frames (200-400 ms, random so nothing phase-locks).
        let hold = 12 + (next() % 13) as u32;
        for _ in 0..hold {
            pump();
            pat.flip(white);
        }
        white = !white;
        pump();
        let (t_vb, t_present) = pat.flip(white);
        transitions.push(Transition { t_vb, t_present, white });
    }
    for _ in 0..24 {
        pump();
        pat.flip(white);
    }
    stop.store(true, Ordering::Release);
    evt.set();
    let _ = consumer.join();
    cap.stop();

    let s = samples.lock().unwrap();
    let mut lat = Vec::new();
    let mut misses = 0;
    let mut late_present = 0;
    for (k, t) in transitions.iter().enumerate() {
        let until = transitions.get(k + 1).map(|n| n.t_vb).unwrap_or(u64::MAX);
        let hit = s.iter().position(|x| x.arrival > t.t_vb && x.arrival < until && if t.white { x.luma > 128.0 } else { x.luma < 64.0 });
        match hit {
            // Require the previous captured frame to still show the old colour (a clean edge).
            Some(i) if i > 0 && (if t.white { s[i - 1].luma < 64.0 } else { s[i - 1].luma > 128.0 }) => {
                lat.push((s[i].arrival - t.t_vb) as f64 / 1e6);
            }
            _ => misses += 1,
        }
        if t.t_present.saturating_sub(t.t_vb) > 2_000_000 {
            late_present += 1;
        }
    }
    if late_present > 0 {
        println!("    note: {late_present} presents returned > 2 ms after vblank");
    }
    Ok(ModeResult { key: key.to_string(), lat_ms: lat, misses, pres_mode })
}

/// Interleaved comparison: one capture session, modes switched in place every `BLOCK`
/// transitions, so every mode samples the same phase between the HDMI source clock and the
/// card's own frame clock (which drifts slowly and dominates run-to-run differences).
fn run_interleaved(pat: &Pattern, opts: &Options, cfg: &Config, keys: &[String], per_mode: u32) -> Result<Vec<ModeResult>, String> {
    const BLOCK: usize = 15;
    let evt = Arc::new(Event::new_auto());
    let e2 = evt.clone();
    let sink = Arc::new(CaptureSink::new(Box::new(move || e2.set()), SignalDetector::new(clock::now_ns(), &[])));
    let mut o = opts.clone();
    o.mode = Some(keys[0].clone());
    let (mut cap, _dev, _mode): (Capture, _, _) = open_cli(&o, cfg, sink.clone())?;
    let modes: Vec<_> = keys
        .iter()
        .map(|k| cap.native_modes().iter().find(|m| m.key().eq_ignore_ascii_case(k)).cloned().ok_or(format!("mode {k} not offered")))
        .collect::<Result<_, _>>()?;
    let samples = Arc::new(Mutex::new(Vec::<Sample>::with_capacity(16384)));
    let stop = Arc::new(AtomicBool::new(false));
    let consumer = {
        let (sink, samples, stop, evt) = (sink.clone(), samples.clone(), stop.clone(), evt.clone());
        std::thread::spawn(move || {
            util::boost_current_thread("Games", windows::Win32::System::Threading::THREAD_PRIORITY_HIGHEST);
            while !stop.load(Ordering::Acquire) {
                evt.wait(50);
                while let Some(f) = sink.mailbox.take() {
                    if let Some(l) = center_luma(&f) {
                        samples.lock().unwrap().push(Sample { arrival: f.arrival_ns, luma: l });
                    }
                }
            }
        })
    };
    for _ in 0..90 {
        pump();
        pat.flip(false);
    }
    let mut rng: u64 = 0x9E3779B97F4A7C15 ^ clock::now_ns();
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    // (transition, mode index)
    let mut transitions: Vec<(Transition, usize)> = Vec::new();
    let mut counts = vec![0u32; keys.len()];
    let mut cur = 0usize;
    let mut white = false;
    let mut block = 0usize;
    while counts.iter().any(|&c| c < per_mode) {
        let mi = block % keys.len();
        block += 1;
        if mi != cur {
            cap.set_mode(&modes[mi])?;
            cur = mi;
            // Let the new format settle.
            for _ in 0..30 {
                pump();
                pat.flip(white);
            }
        }
        for _ in 0..BLOCK {
            let hold = 12 + (next() % 13) as u32;
            for _ in 0..hold {
                pump();
                pat.flip(white);
            }
            white = !white;
            pump();
            let (t_vb, t_present) = pat.flip(white);
            transitions.push((Transition { t_vb, t_present, white }, mi));
            counts[mi] += 1;
        }
    }
    for _ in 0..24 {
        pump();
        pat.flip(white);
    }
    stop.store(true, Ordering::Release);
    evt.set();
    let _ = consumer.join();
    cap.stop();
    let s = samples.lock().unwrap();
    let mut res: Vec<ModeResult> = keys.iter().map(|k| ModeResult { key: k.clone(), lat_ms: vec![], misses: 0, pres_mode: pat.presentation_mode() }).collect();
    let mut csv = String::from("t_s,mode,latency_ms
");
    let t0 = transitions.first().map(|t| t.0.t_vb).unwrap_or(0);
    for (k, (t, mi)) in transitions.iter().enumerate() {
        let until = transitions.get(k + 1).map(|n| n.0.t_vb).unwrap_or(u64::MAX);
        let hit = s.iter().position(|x| x.arrival > t.t_vb && x.arrival < until && if t.white { x.luma > 128.0 } else { x.luma < 64.0 });
        match hit {
            Some(i) if i > 0 && (if t.white { s[i - 1].luma < 64.0 } else { s[i - 1].luma > 128.0 }) => {
                let ms = (s[i].arrival - t.t_vb) as f64 / 1e6;
                res[*mi].lat_ms.push(ms);
                csv.push_str(&format!("{:.3},{},{:.2}
", (t.t_vb - t0) as f64 / 1e9, keys[*mi], ms));
            }
            _ => res[*mi].misses += 1,
        }
    }
    let path = crate::core::config::config_dir().join("loopback_series.csv");
    let _ = std::fs::write(&path, csv);
    println!("  per-transition series written to {}", path.display());
    Ok(res)
}

pub fn run(opts: &Options) -> i32 {
    let _com = ComGuard::init_mta();
    let _tr = TimerResolution::one_ms();
    util::boost_current_thread("Games", windows::Win32::System::Threading::THREAD_PRIORITY_HIGHEST);
    let cfg = Config::load();
    let trials = opts.loopback_trials.unwrap_or(60).clamp(10, 1000);

    println!("Zero loopback latency test");
    let outs = match outputs() {
        Ok(o) => o,
        Err(e) => {
            println!("could not enumerate displays: {e}");
            return 1;
        }
    };
    for (i, o) in outs.iter().enumerate() {
        let r = o.rect;
        println!(
            "  output {i}: {} {}x{} at ({},{}){}",
            String::from_utf16_lossy(&o.device_name[..o.device_name.len() - 1]),
            r.right - r.left,
            r.bottom - r.top,
            r.left,
            r.top,
            if o.primary { "  [primary]" } else { "" }
        );
    }
    let Some(card) = outs.iter().find(|o| !o.primary) else {
        println!(
            "\nNo second display found. Connect the PC's HDMI output to the capture card's HDMI input,\n\
             then press Win+P and choose \"Extend\", and run Zero --loopback again."
        );
        return 2;
    };
    let _mode_guard = set_1080p60(&card.device_name);
    let pat = match Pattern::new(card) {
        Ok(p) => p,
        Err(e) => {
            println!("could not create the pattern window: {e}");
            return 1;
        }
    };

    // "--loopback --screenshot PATH": colour-accuracy capture of the test pattern through
    // Zero's real conversion shader (the screenshot path), while the pattern stays on screen.
    if let Some(path) = opts.screenshot_path.clone() {
        println!("
  colour test: showing bars + grey ramp, capturing through Zero's shader -> {path}");
        for _ in 0..10 {
            pat.show_colour_pattern();
            pump();
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
        let mut o = opts.clone();
        o.loopback = false;
        let worker = std::thread::spawn(move || super::bench::run_screenshot(&o, &path));
        while !worker.is_finished() {
            pump();
            pat.show_colour_pattern();
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
        let code = worker.join().unwrap_or(1);
        drop(pat);
        return code;
    }
    let keys: Vec<String> = match &opts.mode {
        Some(k) => vec![k.clone()],
        None => DEFAULT_MODES.iter().map(|s| s.to_string()).collect(),
    };
    let mut results = Vec::new();
    // "--mode A,B[,C]": interleaved comparison in one session.
    let interleave: Vec<String> = opts.mode.as_deref().filter(|m| m.contains(',')).map(|m| m.split(',').map(|s| s.trim().to_string()).collect()).unwrap_or_default();
    let keys = if interleave.is_empty() { keys } else {
        println!("
  interleaved comparison of {} ({} transitions each, switching every 15)...", interleave.join(" vs "), trials);
        match run_interleaved(&pat, opts, &cfg, &interleave, trials) {
            Ok(r) => {
                for m in &r {
                    println!("    {}: {} ok, {} missed | median {:.1} ms | mean {:.1} | min {:.1} | p90 {:.1} | max {:.1}", m.key, m.lat_ms.len(), m.misses, pct(&m.lat_ms, 0.5), m.lat_ms.iter().sum::<f64>() / m.lat_ms.len().max(1) as f64, pct(&m.lat_ms, 0.0), pct(&m.lat_ms, 0.9), pct(&m.lat_ms, 1.0));
                }
                results = r;
            }
            Err(e) => println!("    failed: {e}"),
        }
        Vec::new()
    };
    for k in &keys {
        println!("\n  measuring {k} ({trials} transitions)...");
        match run_mode(&pat, opts, &cfg, k, trials) {
            Ok(r) => {
                println!(
                    "    {} ok, {} missed | median {:.1} ms | min {:.1} | p90 {:.1} | max {:.1} | pattern window: {}",
                    r.lat_ms.len(),
                    r.misses,
                    pct(&r.lat_ms, 0.5),
                    pct(&r.lat_ms, 0.0),
                    pct(&r.lat_ms, 0.9),
                    pct(&r.lat_ms, 1.0),
                    r.pres_mode
                );
                results.push(r);
            }
            Err(e) => println!("    skipped: {e}"),
        }
    }
    drop(pat);

    println!("\nRESULT: HDMI frame start (vblank) -> complete frame in Zero (card + USB + Windows capture)");
    println!("| Mode | Median | Min | p90 | Max | Samples |");
    println!("|---|---|---|---|---|---|");
    for r in &results {
        println!(
            "| {} | {:.1} ms | {:.1} ms | {:.1} ms | {:.1} ms | {}/{} |",
            r.key,
            pct(&r.lat_ms, 0.5),
            pct(&r.lat_ms, 0.0),
            pct(&r.lat_ms, 0.9),
            pct(&r.lat_ms, 1.0),
            r.lat_ms.len(),
            r.lat_ms.len() + r.misses
        );
    }
    if let Some(r) = results.first() {
        let m = pct(&r.lat_ms, 0.5);
        println!(
            "\nWith Zero's pipeline (~1.2 ms) and a 165 Hz scan-out (~3 ms average), the screen centre shows a console\n\
             frame about {:.0} ms later than a monitor connected directly to the console ({:.1} - 8.3 + 4.2).",
            m - 8.3 + 4.2,
            m
        );
    }
    crate::zlog!("loopback: done ({} modes)", results.len());
    0
}
