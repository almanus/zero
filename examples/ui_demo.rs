//! Standalone demo / visual test bench for Zero's Direct2D UI.
//!
//! ```text
//! cargo run --example ui_demo                    interactive window: fake video + the real UI
//! cargo run --example ui_demo -- --png DIR       render UI states to PNG files, print timings, exit
//! cargo run --release --example ui_demo -- --png DIR [--gap-ms 16]   release timings; --gap-ms
//!                                                idles before each timed frame like a 60 fps video
//! cargo run --example ui_demo -- --auto          scripted run of the real window path, timed per phase
//! ```
//! Interactive keys (when not used by the UI or a hotkey): T toast, D cycle system/dark/light,
//! N toggle "No signal", B cycle the background (sunset city, bright busy, dark scene), Esc
//! leaves full screen. Hotkeys are the defaults from `Config`
//! (F11 full screen, Ctrl+M mute, F3 stats, F9 stopwatch, F12 "screenshot", Ctrl+, settings, Ctrl+Q quit).

#[cfg(not(windows))]
fn main() {
    eprintln!("ui_demo is Windows-only");
}

#[cfg(windows)]
fn main() {
    if let Err(e) = win::main() {
        eprintln!("ui_demo failed: {e}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod win {
    use std::cell::{Cell, RefCell};
    use std::time::Instant;
    use windows::Win32::Foundation::*;
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::*;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::Win32::Graphics::Dxgi::*;
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::*;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::*;
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::{BOOL, HSTRING, Interface, PCSTR, Result, s, w};
    use zero::core::config::{Config, LsMode};
    use zero::core::controller;
    use zero::core::hotkeys::{HotkeyMap, Key, Mods};
    use zero::core::modes::{self, DeviceInfo, PixelFormat, VideoMode};
    use zero::core::stats::StatsSnapshot;
    use zero::core::ui_model::*;
    use zero::platform::windows::ui::{Ui, UiFrameState, system_dark_mode};

    const NS: u64 = 1_000_000;
    /// WM_MOUSELEAVE lives in Win32_UI_Controls, a feature the crate does not enable.
    const WM_MOUSELEAVE: u32 = 0x02A3;

    // ------------------------------------------------------------------ fake app data

    pub struct Fake {
        pub cfg: Config,
        pub rt: RuntimeInfo,
        pub hk: HotkeyMap,
        pub sections: Vec<Section>,
        pub stats: StatsSnapshot,
        pub lines: Vec<String>,
        pub label: String,
        pub status: String,
        pub stats_on: bool,
        pub stopwatch: bool,
        pub fullscreen: bool,
    }

    impl Fake {
        pub fn new() -> Fake {
            let m = |w, h, fps, f| VideoMode { width: w, height: h, fps_num: fps, fps_den: 1, format: f, native_index: 0 };
            let mut ms = vec![
                m(1920, 1080, 60, PixelFormat::Yuy2),
                m(1920, 1080, 60, PixelFormat::Nv12),
                m(1920, 1080, 60, PixelFormat::Mjpeg),
                m(2560, 1440, 30, PixelFormat::Yuy2),
                m(1920, 1080, 30, PixelFormat::Yuy2),
                m(1280, 720, 60, PixelFormat::Yuy2),
                m(1280, 720, 60, PixelFormat::Mjpeg),
                m(3840, 2160, 30, PixelFormat::Mjpeg),
            ];
            modes::sort_for_picker(&mut ms);
            let cur = modes::select_mode(&ms, None);
            let rt = RuntimeInfo {
                devices: vec![
                    DeviceInfo { name: "UGREEN 15389".into(), id: "usb#vid_3188&pid_1000".into() },
                    DeviceInfo { name: "Integrated Webcam".into(), id: "usb#vid_0c45&pid_6a10".into() },
                ],
                current_device: Some(0),
                modes: ms,
                current_mode: cur,
                audio_inputs: vec![AudioDevice { name: "Digital Audio Interface (UGREEN 15389)".into(), id: "in0".into() }],
                audio_outputs: vec![
                    AudioDevice { name: "Speakers (Realtek(R) Audio)".into(), id: "out0".into() },
                    AudioDevice { name: "Headphones (Xbox Wireless Headset)".into(), id: "out1".into() },
                ],
                ls_status: LsStatus::Installed,
                fullscreen: false,
                test_pattern: false,
                status: String::new(),
            };
            let cfg = Config::default();
            let hk = HotkeyMap::from_config(&cfg.hotkeys);
            let stats = StatsSnapshot {
                fps_in: 60.0,
                fps_out: 60.0,
                dropped_total: 0,
                late_total: 2,
                pipe_avg_ms: 2.84,
                pipe_p99_ms: 3.91,
                pipe_max_ms: 5.12,
                upload_avg_ms: 0.61,
                device_age_avg_ms: Some(1.42),
                jitter_ms: 0.18,
                frames_in_total: 36_000,
                frames_out_total: 35_998,
            };
            let lines = vec!["capture  MF async · YUY2 1920×1080 @ 60".into(), "present  flip discard · tearing".into(), "audio    WASAPI shared · 10 ms buffer".into()];
            let mut f = Fake { cfg, rt, hk, sections: vec![], stats, lines, label: String::new(), status: String::new(), stats_on: false, stopwatch: false, fullscreen: false };
            f.rebuild();
            f
        }
        pub fn rebuild(&mut self) {
            self.sections = build_settings(&self.cfg, &self.rt, &self.hk);
            let dev = self.rt.current_device.and_then(|i| self.rt.devices.get(i)).map(|d| d.name.as_str()).unwrap_or("No device");
            self.label = match self.rt.current_mode.and_then(|i| self.rt.modes.get(i)) {
                Some(m) => format!("{dev} · {}", m.label()),
                None => dev.to_string(),
            };
        }
        pub fn state(&self, now: u64, w: u32, h: u32, scale: f32, dark: bool) -> UiFrameState<'_> {
            UiFrameState {
                now_ns: now,
                sections: &self.sections,
                stats: if self.stats_on { Some(&self.stats) } else { None },
                stats_lines: &self.lines,
                mode_label: &self.label,
                status: &self.status,
                muted: self.cfg.audio.muted,
                fullscreen: self.fullscreen,
                stopwatch: self.stopwatch,
                video_rect: [0.0, 0.0, w as f32, h as f32],
                dpi_scale: scale,
                dark,
            }
        }
        /// Apply a UI action like the real app would. Returns (toast, toggle fullscreen, quit).
        pub fn apply(&mut self, ui: &mut Ui, a: &UiAction, now: u64) -> (bool, bool) {
            match a {
                UiAction::Set(SettingId::Mode, Value::Index(i)) => self.rt.current_mode = Some(*i),
                UiAction::Set(SettingId::Device, Value::Index(i)) => self.rt.current_device = Some(*i),
                _ => {}
            }
            let fx = controller::apply(&mut self.cfg, &self.rt, a);
            if let Some(o) = fx.toggle_settings {
                ui.set_settings_open(o, now);
            }
            if fx.toggle_stats {
                self.stats_on = self.cfg.ui.show_stats;
            }
            if fx.toggle_test_pattern {
                self.stopwatch = !self.stopwatch;
            }
            if fx.toggle_stats || fx.toggle_test_pattern {
                ui.set_overlays(self.stats_on, self.stopwatch, now);
            }
            let msg = if fx.screenshot {
                Some("Screenshot saved")
            } else if fx.learn_no_signal {
                Some("Learned the no-signal screen")
            } else if fx.ls_scale_now {
                Some("Sent Ctrl+Alt+S to Lossless Scaling")
            } else if fx.open_config_file {
                Some("Opened config.toml")
            } else if fx.ls_open_guide {
                Some("Opened the Lossless Scaling guide")
            } else if matches!(a, UiAction::ToggleMute) {
                Some(if self.cfg.audio.muted { "Muted" } else { "Sound on" })
            } else {
                None
            };
            if let Some(m) = msg {
                ui.toast(m, now);
            }
            self.rebuild();
            (fx.toggle_fullscreen, fx.quit)
        }
    }

    // ------------------------------------------------------------------ D3D11

    const HLSL: &str = r#"
cbuffer C : register(b0) { float t; float w; float h; float scene; };
struct VO { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
VO vs(uint id : SV_VertexID) {
    VO o; float2 p = float2((id << 1) & 2, id & 2);
    o.uv = p; o.pos = float4(p * float2(2, -2) + float2(-1, 1), 0, 1); return o;
}
float hash(float2 p) { return frac(sin(dot(p, float2(12.9898, 78.233))) * 43758.5453); }
float3 rainbow(float x) { return saturate(abs(frac(x + float3(0.0, 0.33, 0.67)) * 6.0 - 3.0) - 1.0); }
// Bright and busy: sunlit sky, diagonal rainbow stripes, thin dark lines, white blocks (a HUD-ish game frame).
float3 bright(float2 uv, float2 px) {
    float3 col = lerp(float3(0.55, 0.80, 1.0), float3(1.0, 0.97, 0.88), uv.y);
    float d = (px.x + px.y * 0.6) / 46.0 - t * 0.3;
    float band = frac(d);
    float3 stripe = lerp(rainbow(floor(d) * 0.13), float3(1.0, 1.0, 1.0), 0.15);
    if (uv.y > 0.35 && band < 0.55) col = stripe;
    if (frac(px.x / 28.0) < 0.06 || frac(px.y / 28.0) < 0.06) col *= 0.18;
    float2 c = floor(px / float2(150.0, 70.0));
    float2 f = frac(px / float2(150.0, 70.0));
    if (hash(c) > 0.72 && f.x > 0.15 && f.x < 0.85 && f.y > 0.25 && f.y < 0.75) col = float3(1.0, 1.0, 1.0);
    float sun = length(px - float2(w * 0.78, h * 0.18));
    col = lerp(col, float3(1.0, 0.98, 0.9), smoothstep(90.0, 70.0, sun));
    return col;
}
// A dark scene: night street, dim walls, a few bright lights and a neon line.
float3 night(float2 uv, float2 px) {
    float3 col = lerp(float3(0.015, 0.02, 0.05), float3(0.05, 0.04, 0.06), uv.y);
    float2 c = floor(px / 120.0);
    float2 f = frac(px / 120.0) - 0.5;
    float r = length(f);
    float lit = step(0.8, hash(c));
    col += lit * float3(1.0, 0.75, 0.4) * smoothstep(0.12, 0.02, r);
    col += lit * float3(1.0, 0.6, 0.3) * 0.15 * exp(-r * 8.0);
    float neon = abs(uv.y - 0.9 - 0.02 * sin(px.x / 90.0 + t));
    col += float3(0.1, 0.9, 1.0) * smoothstep(0.004, 0.0, neon);
    col += float3(0.1, 0.9, 1.0) * 0.25 * exp(-neon * 120.0);
    if (frac(px.x / 64.0) < 0.03) col += 0.03;
    return col;
}
float4 ps(VO i) : SV_Target {
    float2 uv = i.uv; float asp = w / h; float2 p = float2((uv.x - 0.5) * asp, uv.y - 0.5);
    if (scene > 0.5 && scene < 1.5) return float4(bright(uv, uv * float2(w, h)), 1.0);
    if (scene > 1.5) return float4(night(uv, uv * float2(w, h)), 1.0);
    float3 col = lerp(float3(1.0, 0.56, 0.28), float3(0.12, 0.20, 0.55), saturate((0.75 - uv.y) * 1.5));
    float d = length(p - float2(0.45 * sin(t * 0.15), -0.12));
    col = lerp(col, float3(1.0, 0.92, 0.65), smoothstep(0.105, 0.095, d));
    col += float3(1.0, 0.6, 0.3) * 0.25 * exp(-d * 6.0);
    float hills = 0.66 + 0.035 * sin(p.x * 5.0 + t * 0.4) + 0.02 * sin(p.x * 13.0 - t * 0.7);
    float bxf = p.x * 9.0 + t * 0.25; float bx = floor(bxf);
    float bh = 0.40 + 0.22 * hash(float2(bx, 3.0));
    if (uv.y > bh && frac(bxf) > 0.10) {
        col = lerp(float3(0.07, 0.07, 0.11), float3(0.16, 0.12, 0.20), hash(float2(bx, 7.0)));
        float2 cell = floor(float2(bxf * 5.0, uv.y * 60.0));
        float2 f = frac(float2(bxf * 5.0, uv.y * 60.0));
        if (f.x > 0.3 && f.y > 0.35 && hash(cell) > 0.55) col = float3(1.0, 0.82, 0.42) * (0.7 + 0.3 * hash(cell + 1.0));
    }
    if (uv.y > hills) {
        col = lerp(float3(0.10, 0.33, 0.16), float3(0.02, 0.07, 0.04), saturate((uv.y - hills) * 3.0));
        if (uv.y > 0.86 && uv.y < 0.875 && frac(p.x * 6.0 + t * 1.2) > 0.5) col = float3(0.95, 0.93, 0.85);
    }
    if (uv.y > 0.885) {
        float2 g = float2(p.x * 22.0 - t * 2.0, uv.y * 26.0);
        float2 c = floor(g);
        float3 neon = saturate(abs(frac(hash(c) + float3(0.0, 0.33, 0.67)) * 6.0 - 3.0) - 1.0);
        float lit = step(0.35, hash(c + 5.0)) * step(0.12, frac(g.x)) * step(0.15, frac(g.y));
        col = lerp(col, neon * (0.6 + 0.4 * hash(c + 9.0)), lit);
    }
    col *= 0.88 + 0.12 * float3(sin(t * 0.9 + p.x * 3.0), sin(t * 1.1 + p.y * 4.0 + 2.0), sin(t * 0.7 + 4.0));
    return float4(col, 1.0);
}
"#;

    pub struct Gpu {
        pub device: ID3D11Device,
        pub ctx: ID3D11DeviceContext,
        pub factory: IDXGIFactory2,
        vs: ID3D11VertexShader,
        ps: ID3D11PixelShader,
        cb: ID3D11Buffer,
        q_disjoint: ID3D11Query,
        q_t0: ID3D11Query,
        q_t1: ID3D11Query,
    }

    fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
        let mut blob = None;
        let mut err = None;
        let r = unsafe { D3DCompile(HLSL.as_ptr() as _, HLSL.len(), PCSTR::null(), None, None::<&ID3DInclude>, entry, target, 0, 0, &mut blob, Some(&mut err)) };
        if let Err(e) = r {
            if let Some(err) = err {
                let msg = unsafe { std::slice::from_raw_parts(err.GetBufferPointer() as *const u8, err.GetBufferSize()) };
                eprintln!("{}", String::from_utf8_lossy(msg));
            }
            return Err(e);
        }
        Ok(blob.unwrap())
    }

    fn bytes(b: &ID3DBlob) -> &[u8] {
        unsafe { std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()) }
    }

    /// Raw GetData so S_FALSE ("not ready") can be told apart from S_OK.
    unsafe fn query_ready(ctx: &ID3D11DeviceContext, q: &ID3D11Query, out: *mut core::ffi::c_void, size: u32) -> bool {
        unsafe { (Interface::vtable(ctx).GetData)(Interface::as_raw(ctx), Interface::as_raw(q), out, size, 0) == S_OK }
    }

    impl Gpu {
        pub fn new() -> Result<Gpu> {
            unsafe {
                let mut device = None;
                let mut ctx = None;
                D3D11CreateDevice(
                    None::<&IDXGIAdapter>,
                    D3D_DRIVER_TYPE_HARDWARE,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut ctx),
                )?;
                let device = device.unwrap();
                let ctx = ctx.unwrap();
                let dxgi: IDXGIDevice = device.cast()?;
                let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
                let vsb = compile(s!("vs"), s!("vs_5_0"))?;
                let psb = compile(s!("ps"), s!("ps_5_0"))?;
                let mut vs = None;
                device.CreateVertexShader(bytes(&vsb), None::<&ID3D11ClassLinkage>, Some(&mut vs))?;
                let mut ps = None;
                device.CreatePixelShader(bytes(&psb), None::<&ID3D11ClassLinkage>, Some(&mut ps))?;
                let bd = D3D11_BUFFER_DESC { ByteWidth: 16, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, ..Default::default() };
                let mut cb = None;
                device.CreateBuffer(&bd, None, Some(&mut cb))?;
                let mk = |q| -> Result<ID3D11Query> {
                    let mut out = None;
                    device.CreateQuery(&D3D11_QUERY_DESC { Query: q, MiscFlags: 0 }, Some(&mut out))?;
                    Ok(out.unwrap())
                };
                Ok(Gpu {
                    q_disjoint: mk(D3D11_QUERY_TIMESTAMP_DISJOINT)?,
                    q_t0: mk(D3D11_QUERY_TIMESTAMP)?,
                    q_t1: mk(D3D11_QUERY_TIMESTAMP)?,
                    device,
                    ctx,
                    factory,
                    vs: vs.unwrap(),
                    ps: ps.unwrap(),
                    cb: cb.unwrap(),
                })
            }
        }

        pub fn rtv(&self, sc: &IDXGISwapChain1) -> Result<ID3D11RenderTargetView> {
            unsafe {
                let bb: ID3D11Texture2D = sc.GetBuffer(0)?;
                let mut rtv = None;
                self.device.CreateRenderTargetView(&bb, None, Some(&mut rtv))?;
                Ok(rtv.unwrap())
            }
        }

        /// The fake "video": an animated sunset city (sharp details make the blur visible), a
        /// bright busy frame or a dark scene (`scene` 0, 1, 2).
        pub fn draw_video(&self, rtv: &ID3D11RenderTargetView, w: u32, h: u32, t: f32, scene: u32) {
            unsafe {
                let data = [t, w as f32, h as f32, scene as f32];
                self.ctx.UpdateSubresource(&self.cb, 0, None, data.as_ptr() as _, 0, 0);
                self.ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None::<&ID3D11DepthStencilView>);
                self.ctx.RSSetViewports(Some(&[D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: w as f32, Height: h as f32, MinDepth: 0.0, MaxDepth: 1.0 }]));
                self.ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                self.ctx.IASetInputLayout(None::<&ID3D11InputLayout>);
                self.ctx.VSSetShader(&self.vs, None);
                self.ctx.PSSetShader(&self.ps, None);
                self.ctx.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
                self.ctx.Draw(3, 0);
                self.ctx.OMSetRenderTargets(None, None::<&ID3D11DepthStencilView>);
            }
        }

        /// GPU time (ms) of whatever `f` submits, measured with timestamp queries (blocking).
        pub fn time_gpu(&self, f: impl FnOnce()) -> f64 {
            unsafe {
                self.ctx.Begin(&self.q_disjoint);
                self.ctx.End(&self.q_t0);
                f();
                self.ctx.End(&self.q_t1);
                self.ctx.End(&self.q_disjoint);
                self.ctx.Flush();
                let mut dj = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
                while !query_ready(&self.ctx, &self.q_disjoint, &mut dj as *mut _ as _, size_of::<D3D11_QUERY_DATA_TIMESTAMP_DISJOINT>() as u32) {
                    std::hint::spin_loop();
                }
                let (mut a, mut b) = (0u64, 0u64);
                while !query_ready(&self.ctx, &self.q_t0, &mut a as *mut _ as _, 8) {}
                while !query_ready(&self.ctx, &self.q_t1, &mut b as *mut _ as _, 8) {}
                if dj.Disjoint.as_bool() || dj.Frequency == 0 {
                    return f64::NAN;
                }
                b.saturating_sub(a) as f64 * 1000.0 / dj.Frequency as f64
            }
        }
    }

    fn swap_desc(w: u32, h: u32, effect: DXGI_SWAP_EFFECT, scaling: DXGI_SCALING) -> DXGI_SWAP_CHAIN_DESC1 {
        DXGI_SWAP_CHAIN_DESC1 {
            Width: w,
            Height: h,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: BOOL(0),
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: scaling,
            SwapEffect: effect,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: 0,
        }
    }

    // ------------------------------------------------------------------ PNG mode

    fn save_png(gpu: &Gpu, sc: &IDXGISwapChain1, path: &std::path::Path) -> Result<()> {
        unsafe {
            let bb: ID3D11Texture2D = sc.GetBuffer(0)?;
            let mut d = D3D11_TEXTURE2D_DESC::default();
            bb.GetDesc(&mut d);
            d.Usage = D3D11_USAGE_STAGING;
            d.BindFlags = 0;
            d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            d.MiscFlags = 0;
            let mut st = None;
            gpu.device.CreateTexture2D(&d, None, Some(&mut st))?;
            let st = st.unwrap();
            gpu.ctx.CopyResource(&st, &bb);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            gpu.ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            let (w, h) = (d.Width as usize, d.Height as usize);
            let mut buf = vec![0u8; w * h * 4];
            for y in 0..h {
                let src = std::slice::from_raw_parts((m.pData as *const u8).add(y * m.RowPitch as usize), w * 4);
                buf[y * w * 4..(y + 1) * w * 4].copy_from_slice(src);
            }
            gpu.ctx.Unmap(&st, 0);
            for px in buf.as_chunks_mut::<4>().0 {
                px[3] = 255;
            }
            let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let stream = wic.CreateStream()?;
            stream.InitializeFromFilename(&HSTRING::from(path.as_os_str()), GENERIC_WRITE.0)?;
            let enc = wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
            enc.Initialize(&stream, WICBitmapEncoderNoCache)?;
            let mut frame = None;
            enc.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
            let frame = frame.unwrap();
            frame.Initialize(None)?;
            frame.SetSize(w as u32, h as u32)?;
            let mut fmt = GUID_WICPixelFormat32bppBGRA;
            frame.SetPixelFormat(&mut fmt)?;
            frame.WritePixels(h as u32, (w * 4) as u32, &buf)?;
            frame.Commit()?;
            enc.Commit()?;
        }
        Ok(())
    }

    struct Offscreen {
        sc: IDXGISwapChain1,
        rtv: Option<ID3D11RenderTargetView>,
        w: u32,
        h: u32,
    }

    impl Offscreen {
        fn new(gpu: &Gpu, w: u32, h: u32) -> Result<Offscreen> {
            let sc = unsafe { gpu.factory.CreateSwapChainForComposition(&gpu.device, &swap_desc(w, h, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_SCALING_STRETCH), None::<&IDXGIOutput>)? };
            let rtv = Some(gpu.rtv(&sc)?);
            Ok(Offscreen { sc, rtv, w, h })
        }
        /// Exercises the resize path: the UI must release the back buffer first.
        fn resize(&mut self, gpu: &Gpu, ui: &mut Ui, w: u32, h: u32) -> Result<()> {
            ui.release_targets();
            self.rtv = None;
            unsafe { self.sc.ResizeBuffers(0, w, h, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))? };
            self.rtv = Some(gpu.rtv(&self.sc)?);
            self.w = w;
            self.h = h;
            Ok(())
        }
    }

    #[derive(Default)]
    struct Timing {
        name: String,
        cpu: Vec<f64>,
        gpu: Vec<f64>,
        renders: u64,
    }

    fn stats_of(v: &mut Vec<f64>) -> (f64, f64, f64) {
        v.retain(|x| x.is_finite());
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        if v.is_empty() {
            return (0.0, 0.0, 0.0);
        }
        let avg = v.iter().sum::<f64>() / v.len() as f64;
        let p99 = v[((v.len() as f64 * 0.99) as usize).min(v.len() - 1)];
        (avg, v[v.len() / 2], p99)
    }

    struct Bench<'a> {
        gpu: &'a Gpu,
        off: Offscreen,
        fake: Fake,
        scale: f32,
        dark: bool,
        dir: std::path::PathBuf,
        timings: Vec<Timing>,
        /// Idle gap before each measured frame (emulates drawing once per video frame).
        gap_ms: u64,
        /// Background: 0 sunset city, 1 bright busy, 2 dark scene.
        scene: u32,
    }

    impl Bench<'_> {
        fn frame(&mut self, ui: &mut Ui, now: u64) -> Result<()> {
            let rtv = self.off.rtv.clone().unwrap();
            self.gpu.draw_video(&rtv, self.off.w, self.off.h, now as f32 / 1e9, self.scene);
            let st = self.fake.state(now, self.off.w, self.off.h, self.scale, self.dark);
            if ui.needs_draw(&st) {
                ui.draw(&self.off.sc, &st)?;
            }
            Ok(())
        }
        /// Draw a frame every 16 ms from `from` to `to` (lets animations settle like on screen).
        fn run(&mut self, ui: &mut Ui, from: u64, to: u64) -> Result<()> {
            let mut now = from;
            while now <= to {
                self.frame(ui, now)?;
                now += 16 * NS;
            }
            Ok(())
        }
        /// Draw `n` times at a fixed time, timing only the UI (QPC for CPU, timestamps for GPU).
        fn measure(&mut self, ui: &mut Ui, now: u64, name: &str, n: usize) -> Result<()> {
            let mut t = Timing { name: name.into(), ..Default::default() };
            let mut renders0 = 0;
            for i in 0..n + 10 {
                let rtv = self.off.rtv.clone().unwrap();
                self.gpu.draw_video(&rtv, self.off.w, self.off.h, now as f32 / 1e9, self.scene);
                let st = self.fake.state(now, self.off.w, self.off.h, self.scale, self.dark);
                let mut cpu = 0.0;
                if self.gap_ms > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(self.gap_ms));
                }
                let mut res = Ok(());
                let g = self.gpu.time_gpu(|| {
                    let t0 = Instant::now();
                    if ui.needs_draw(&st) {
                        res = ui.draw(&self.off.sc, &st);
                    }
                    cpu = t0.elapsed().as_secs_f64() * 1000.0;
                });
                res?;
                if i == 9 {
                    renders0 = ui.debug_layer_renders();
                }
                if i >= 10 {
                    t.cpu.push(cpu);
                    t.gpu.push(g);
                }
            }
            t.renders = ui.debug_layer_renders() - renders0;
            self.timings.push(t);
            Ok(())
        }
        fn save(&self, name: &str) -> Result<()> {
            let p = self.dir.join(name);
            save_png(self.gpu, &self.off.sc, &p)?;
            println!("wrote {}", p.display());
            Ok(())
        }
    }

    fn t(ms: u64) -> u64 {
        10_000 * NS + ms * NS
    }

    fn center(r: [f32; 4]) -> (f32, f32) {
        (r[0] + r[2] * 0.5, r[1] + r[3] * 0.5)
    }

    fn png_mode(dir: &str, gap_ms: u64) -> Result<()> {
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).map_err(|e| windows::core::Error::new(E_FAIL, e.to_string()))?;
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        let gpu = Gpu::new()?;
        let off = Offscreen::new(&gpu, 1920, 1080)?;
        let mut b = Bench { gpu: &gpu, off, fake: Fake::new(), scale: 1.0, dark: true, dir, timings: vec![], gap_ms, scene: 0 };
        const N: usize = 300;

        // 0. Nothing visible: what playing costs.
        {
            let mut ui = Ui::new(&gpu.device)?;
            println!("fonts: {:?}", ui.font_families());
            b.frame(&mut ui, t(0))?;
            b.measure(&mut ui, t(10), "hidden (playing)", N)?;
        }
        // 1. Bar with hover + tooltip.
        for dark in [true, false] {
            b.dark = dark;
            let mut ui = Ui::new(&gpu.device)?;
            ui.on_mouse_move(900.0, 500.0, t(0));
            b.run(&mut ui, t(0), t(200))?;
            let (x, y) = center(ui.debug_bar_button_rect(1).unwrap());
            ui.on_mouse_move(x, y, t(210));
            b.run(&mut ui, t(210), t(1100))?;
            b.measure(&mut ui, t(1100), if dark { "bar + tooltip (dark)" } else { "bar + tooltip (light)" }, N)?;
            b.save(if dark { "01_bar_dark.png" } else { "06_bar_light.png" })?;
        }
        // 2. Settings sheet (dark, light), 3. scrolled to the end, 4. Choice popup + pick.
        for dark in [true, false] {
            b.dark = dark;
            let mut ui = Ui::new(&gpu.device)?;
            ui.on_mouse_move(300.0, 300.0, t(0));
            ui.set_settings_open(true, t(0));
            b.run(&mut ui, t(0), t(400))?;
            if let Some(r) = ui.debug_control_rect(SettingId::Present) {
                let (x, y) = center(r);
                ui.on_mouse_move(x + r[2] * 0.3, y, t(410));
            }
            b.run(&mut ui, t(410), t(1500))?;
            b.measure(&mut ui, t(1500), if dark { "settings sheet (dark)" } else { "settings sheet (light)" }, N)?;
            b.save(if dark { "02_sheet_dark.png" } else { "07_sheet_light.png" })?;
            if !dark {
                break;
            }
            ui.on_key(Key::End, Mods::default(), t(1600));
            b.run(&mut ui, t(1600), t(2600))?;
            b.save("03_sheet_scrolled_dark.png")?;
            ui.on_key(Key::Home, Mods::default(), t(2700));
            b.run(&mut ui, t(2700), t(3700))?;
            let (x, y) = center(ui.debug_control_rect(SettingId::Mode).unwrap());
            ui.on_mouse_move(x, y, t(3710));
            ui.on_mouse_button(x, y, true, t(3720));
            ui.on_mouse_button(x, y, false, t(3730));
            b.run(&mut ui, t(3730), t(3800))?;
            let (ix, iy) = center(ui.debug_popup_item_rect(1).expect("popup open"));
            ui.on_mouse_move(ix, iy, t(3810));
            b.run(&mut ui, t(3810), t(4200))?;
            b.measure(&mut ui, t(4200), "sheet + choice popup (dark)", N)?;
            b.save("04_popup_dark.png")?;
            ui.on_mouse_button(ix, iy, true, t(4300));
            let a = ui.on_mouse_button(ix, iy, false, t(4310));
            println!("popup pick item 1 -> {a:?}");
            assert_eq!(a, Some(UiAction::Set(SettingId::Mode, Value::Index(1))));
            if let Some(a) = a {
                b.fake.apply(&mut ui, &a, t(4310));
            }
            // Toggle a switch and drag a slider through the real input path.
            let (tx, ty) = center(ui.debug_control_rect(SettingId::AudioEnabled).unwrap());
            ui.on_mouse_move(tx, ty, t(4400));
            ui.on_mouse_button(tx, ty, true, t(4410));
            let a = ui.on_mouse_button(tx, ty, false, t(4420));
            println!("toggle 'Play console audio' -> {a:?}");
            assert_eq!(a, Some(UiAction::Set(SettingId::AudioEnabled, Value::Bool(false))));
            b.fake.apply(&mut ui, &a.unwrap(), t(4420));
            b.run(&mut ui, t(4420), t(4600))?;
            let r = ui.debug_control_rect(SettingId::Sharpen).unwrap();
            let (sx, sy) = (r[0] + 12.0, r[1] + r[3] * 0.5);
            ui.on_mouse_move(sx, sy, t(4700));
            let a0 = ui.on_mouse_button(sx, sy, true, t(4710));
            ui.on_mouse_move(sx + 74.0, sy, t(4720));
            let live = ui.take_action();
            let a1 = ui.on_mouse_button(sx + 74.0, sy, false, t(4730));
            println!("drag 'Sharpen' -> down {a0:?}, live {live:?}, up {a1:?}");
            if let Some(a) = a1 {
                b.fake.apply(&mut ui, &a, t(4730));
            }
            b.run(&mut ui, t(4730), t(5200))?;
            b.save("10_after_edits_dark.png")?;
        }
        b.dark = true;
        // 5. Stats + stopwatch + toast (bar hidden).
        {
            let mut ui = Ui::new(&gpu.device)?;
            b.fake.stats_on = true;
            b.fake.stopwatch = true;
            b.frame(&mut ui, t(0))?;
            b.measure(&mut ui, t(12_345), "stats + stopwatch", N)?;
            ui.toast("Screenshot saved", t(11_500));
            b.frame(&mut ui, t(12_345))?;
            b.save("05_stats_stopwatch_toast_dark.png")?;
            b.fake.stopwatch = false;
            let mut ui = Ui::new(&gpu.device)?;
            b.frame(&mut ui, t(0))?;
            b.measure(&mut ui, t(5000), "stats only", N)?;
            b.fake.stats_on = false;
            b.fake.stopwatch = true;
            let mut ui = Ui::new(&gpu.device)?;
            b.frame(&mut ui, t(0))?;
            b.measure(&mut ui, t(7777), "stopwatch only", N)?;
            b.fake.stopwatch = false;
        }
        // 8. No signal.
        {
            b.fake.status = "No signal".into();
            let mut ui = Ui::new(&gpu.device)?;
            ui.on_mouse_move(900.0, 500.0, t(0));
            b.run(&mut ui, t(0), t(400))?;
            b.save("08_no_signal_dark.png")?;
            b.fake.status.clear();
        }
        // 9. 1440p at 125 % after a resize (release_targets path), sheet + bar.
        {
            let mut ui = Ui::new(&gpu.device)?;
            ui.on_mouse_move(900.0, 500.0, t(0));
            b.run(&mut ui, t(0), t(100))?;
            b.off.resize(&gpu, &mut ui, 2560, 1440)?;
            b.scale = 1.25;
            ui.set_settings_open(true, t(200));
            b.run(&mut ui, t(200), t(600))?;
            b.measure(&mut ui, t(600), "settings sheet 1440p @125%", N)?;
            b.save("09_sheet_1440p_125.png")?;
            println!("text layouts cached: {}", ui.debug_text_cache_len());
            // Bar alone at 1440p @125 % (the sheet closed, bar hovered).
            ui.set_settings_open(false, t(700));
            let (x, y) = center(ui.debug_bar_button_rect(4).unwrap());
            ui.on_mouse_move(x, y, t(710));
            b.run(&mut ui, t(710), t(1000))?;
            b.measure(&mut ui, t(1000), "bar 1440p @125%", N)?;
            b.save("16_bar_1440p_125.png")?;
            b.off.resize(&gpu, &mut ui, 1920, 1080)?;
            b.scale = 1.0;
        }
        // 11-15. Glass over a bright busy frame and over a dark scene.
        for (scene, dark, name) in [(1, true, "11_bar_bright_dark.png"), (1, false, "12_bar_bright_light.png"), (2, true, "13_bar_darkscene_dark.png"), (2, false, "17_bar_darkscene_light.png")] {
            b.scene = scene;
            b.dark = dark;
            let mut ui = Ui::new(&gpu.device)?;
            ui.on_mouse_move(900.0, 500.0, t(0));
            b.run(&mut ui, t(0), t(200))?;
            let (x, y) = center(ui.debug_bar_button_rect(2).unwrap());
            ui.on_mouse_move(x, y, t(210));
            b.run(&mut ui, t(210), t(500))?;
            if scene == 1 && dark {
                b.measure(&mut ui, t(500), "bar (bright busy, dark)", N)?;
            }
            ui.toast("Screenshot saved", t(300));
            b.run(&mut ui, t(500), t(700))?;
            b.save(name)?;
        }
        for (scene, dark, name) in [(1, true, "14_sheet_bright_dark.png"), (1, false, "15_popup_bright_light.png")] {
            b.scene = scene;
            b.dark = dark;
            let mut ui = Ui::new(&gpu.device)?;
            ui.on_mouse_move(300.0, 300.0, t(0));
            ui.set_settings_open(true, t(0));
            b.run(&mut ui, t(0), t(400))?;
            if !dark {
                let (x, y) = center(ui.debug_control_rect(SettingId::Mode).unwrap());
                ui.on_mouse_move(x, y, t(410));
                ui.on_mouse_button(x, y, true, t(420));
                ui.on_mouse_button(x, y, false, t(430));
                b.run(&mut ui, t(430), t(700))?;
            }
            b.save(name)?;
        }
        b.scene = 0;
        b.dark = true;
        // 18. Spring: the bar 60 ms into its appearance (scaled, overshooting soon after).
        {
            b.scene = 1;
            let mut ui = Ui::new(&gpu.device)?;
            ui.on_mouse_move(900.0, 500.0, t(0));
            b.run(&mut ui, t(0), t(64))?;
            b.save("18_bar_spring_64ms.png")?;
            b.scene = 0;
        }

        println!(
            "\nUI draw cost per frame ({N} frames each, {} build, {})",
            if cfg!(debug_assertions) { "debug" } else { "release" },
            if gap_ms > 0 { format!("{gap_ms} ms idle before each frame") } else { "back-to-back frames".to_string() }
        );
        println!("{:<30} {:>9} {:>9} {:>9}   {:>9} {:>9} {:>9}  {:>9}", "state", "cpu avg", "cpu p50", "cpu p99", "gpu avg", "gpu p50", "gpu p99", "re-render");
        for t in &mut b.timings {
            let (ca, cm, cp) = stats_of(&mut t.cpu);
            let (ga, gm, gp) = stats_of(&mut t.gpu);
            println!("{:<30} {:>7.3}ms {:>7.3}ms {:>7.3}ms   {:>7.3}ms {:>7.3}ms {:>7.3}ms  {:>9}", t.name, ca, cm, cp, ga, gm, gp, t.renders);
        }
        Ok(())
    }

    // ------------------------------------------------------------------ interactive mode

    enum Ev {
        Move(f32, f32),
        Button(f32, f32, bool),
        Wheel(f32, f32, f32),
        Key(u32),
        Leave,
        Size,
    }

    thread_local! {
        static EVENTS: RefCell<Vec<Ev>> = const { RefCell::new(Vec::new()) };
        static CURSOR: Cell<bool> = const { Cell::new(true) };
        static TRACKING: Cell<bool> = const { Cell::new(false) };
    }

    fn push(e: Ev) {
        EVENTS.with(|q| q.borrow_mut().push(e));
    }

    fn lp_xy(lp: LPARAM) -> (f32, f32) {
        ((lp.0 & 0xffff) as i16 as f32, ((lp.0 >> 16) & 0xffff) as i16 as f32)
    }

    extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        unsafe {
            match msg {
                WM_MOUSEMOVE => {
                    if !TRACKING.get() {
                        let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                        let _ = TrackMouseEvent(&mut tme);
                        TRACKING.set(true);
                    }
                    let (x, y) = lp_xy(lp);
                    push(Ev::Move(x, y));
                    LRESULT(0)
                }
                WM_MOUSELEAVE => {
                    TRACKING.set(false);
                    push(Ev::Leave);
                    LRESULT(0)
                }
                WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                    SetCapture(hwnd);
                    let (x, y) = lp_xy(lp);
                    push(Ev::Button(x, y, true));
                    LRESULT(0)
                }
                WM_LBUTTONUP => {
                    let _ = ReleaseCapture();
                    let (x, y) = lp_xy(lp);
                    push(Ev::Button(x, y, false));
                    LRESULT(0)
                }
                WM_MOUSEWHEEL => {
                    let delta = ((wp.0 >> 16) & 0xffff) as i16 as f32 / WHEEL_DELTA as f32;
                    let (x, y) = lp_xy(lp);
                    let mut pt = POINT { x: x as i32, y: y as i32 };
                    let _ = ScreenToClient(hwnd, &mut pt);
                    push(Ev::Wheel(pt.x as f32, pt.y as f32, delta));
                    LRESULT(0)
                }
                WM_KEYDOWN | WM_SYSKEYDOWN => {
                    if msg == WM_SYSKEYDOWN && wp.0 as u16 == VK_F4.0 {
                        return DefWindowProcW(hwnd, msg, wp, lp);
                    }
                    push(Ev::Key(wp.0 as u32));
                    LRESULT(0)
                }
                WM_SIZE => {
                    push(Ev::Size);
                    LRESULT(0)
                }
                WM_DPICHANGED => {
                    let r = &*(lp.0 as *const RECT);
                    let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                    push(Ev::Size);
                    LRESULT(0)
                }
                WM_SETCURSOR if (lp.0 & 0xffff) as u32 == HTCLIENT => {
                    if CURSOR.get() {
                        SetCursor(LoadCursorW(None, IDC_ARROW).ok());
                    } else {
                        SetCursor(None);
                    }
                    LRESULT(1)
                }
                WM_ERASEBKGND => LRESULT(1),
                WM_DESTROY => {
                    PostQuitMessage(0);
                    LRESULT(0)
                }
                _ => DefWindowProcW(hwnd, msg, wp, lp),
            }
        }
    }

    fn map_key(vk: u32) -> Option<Key> {
        let k = VIRTUAL_KEY(vk as u16);
        Some(match k {
            VK_ESCAPE => Key::Escape,
            VK_SPACE => Key::Space,
            VK_RETURN => Key::Enter,
            VK_TAB => Key::Tab,
            VK_BACK => Key::Backspace,
            VK_DELETE => Key::Delete,
            VK_INSERT => Key::Insert,
            VK_HOME => Key::Home,
            VK_END => Key::End,
            VK_PRIOR => Key::PageUp,
            VK_NEXT => Key::PageDown,
            VK_LEFT => Key::Left,
            VK_RIGHT => Key::Right,
            VK_UP => Key::Up,
            VK_DOWN => Key::Down,
            VK_SNAPSHOT => Key::PrintScreen,
            VK_PAUSE => Key::Pause,
            VK_OEM_COMMA => Key::Comma,
            VK_OEM_PERIOD => Key::Period,
            VK_OEM_MINUS => Key::Minus,
            VK_OEM_PLUS => Key::Equals,
            _ if (VK_F1.0..=VK_F24.0).contains(&k.0) => Key::F((k.0 - VK_F1.0 + 1) as u8),
            _ if (0x30..=0x39).contains(&vk) || (0x41..=0x5A).contains(&vk) => Key::Char(vk as u8 as char),
            _ => return None,
        })
    }

    fn mods() -> Mods {
        let down = |k: VIRTUAL_KEY| unsafe { GetKeyState(k.0 as i32) } < 0;
        Mods { ctrl: down(VK_CONTROL), alt: down(VK_MENU), shift: down(VK_SHIFT), meta: down(VK_LWIN) || down(VK_RWIN) }
    }

    fn client_size(hwnd: HWND) -> (u32, u32) {
        let mut r = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut r);
        }
        ((r.right - r.left).max(0) as u32, (r.bottom - r.top).max(0) as u32)
    }

    fn set_fullscreen(hwnd: HWND, on: bool, saved: &mut RECT) {
        unsafe {
            if on {
                let _ = GetWindowRect(hwnd, saved);
                let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
                let _ = GetMonitorInfoW(mon, &mut mi);
                SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_POPUP | WS_VISIBLE).0 as isize);
                let r = mi.rcMonitor;
                let _ = SetWindowPos(hwnd, Some(HWND_TOP), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_FRAMECHANGED);
            } else {
                SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_OVERLAPPEDWINDOW | WS_VISIBLE).0 as isize);
                let r = *saved;
                let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_FRAMECHANGED | SWP_NOZORDER);
            }
        }
    }

    fn window_mode(auto: bool) -> Result<()> {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let hinst: HINSTANCE = GetModuleHandleW(None)?.into();
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(wndproc),
                hInstance: hinst,
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                lpszClassName: w!("ZeroUiDemo"),
                ..Default::default()
            };
            RegisterClassExW(&wc);
            let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("ZeroUiDemo"), w!("Zero UI demo"), WS_OVERLAPPEDWINDOW | WS_VISIBLE, CW_USEDEFAULT, CW_USEDEFAULT, 1600, 940, None, None, Some(hinst), None)?;

            let gpu = Gpu::new()?;
            let (mut w, mut h) = client_size(hwnd);
            let sc = gpu.factory.CreateSwapChainForHwnd(&gpu.device, hwnd, &swap_desc(w.max(1), h.max(1), DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_SCALING_NONE), None, None::<&IDXGIOutput>)?;
            let _ = gpu.factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
            let mut rtv = Some(gpu.rtv(&sc)?);
            let mut ui = Ui::new(&gpu.device)?;
            println!("fonts: {:?}", ui.font_families());
            println!("Move the mouse to show the bar. Keys: T toast, D dark/light/system, N no-signal, F3 stats, F9 stopwatch, Ctrl+, settings, F11 full screen, Ctrl+Q quit.");
            let mut fake = Fake::new();
            fake.cfg.lossless.mode = LsMode::Off;
            fake.rebuild();
            ui.set_autohide_ms(fake.cfg.ui.autohide_ms);
            let start = Instant::now();
            let mut theme_override: Option<bool> = None;
            let mut scene = 0u32;
            let mut saved = RECT::default();
            let mut fullscreen = false;
            let mut cpu = Vec::<f64>::new();
            let mut gpu_ms = Vec::<f64>::new();
            let mut last_report = Instant::now();
            let mut cursor_shown = true;
            let mut msg = MSG::default();
            // --auto: scripted smoke test of the real window path, timed per phase.
            let mut auto_step = 0usize;
            let mut phases: Vec<(&'static str, Vec<f64>, Vec<f64>, usize)> = vec![("startup (hidden)", vec![], vec![], 0)];
            'outer: loop {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_QUIT {
                        break 'outer;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                let now = start.elapsed().as_nanos() as u64 + 1_000 * NS;
                let events: Vec<Ev> = EVENTS.with(|q| std::mem::take(&mut *q.borrow_mut()));
                let mut resized = false;
                let mut toggle_fs = false;
                let mut actions = Vec::new();
                if auto {
                    let el = start.elapsed().as_secs_f64();
                    let post = |m: u32, wp: usize, lp: isize| {
                        let _ = PostMessageW(Some(hwnd), m, WPARAM(wp), LPARAM(lp));
                    };
                    if (0.4..8.5).contains(&el) {
                        let x = (420.0 + 260.0 * (el * 2.0).sin()) as isize;
                        post(WM_MOUSEMOVE, 0, (300 << 16) | x);
                    }
                    let sched = [0.5, 1.5, 2.5, 3.0, 4.0, 4.5, 6.0, 7.5, 8.5, 11.0, 12.5, 13.5];
                    if auto_step < sched.len() && el >= sched[auto_step] {
                        let mut phase = None;
                        match auto_step {
                            0 => phase = Some("bar visible"),
                            1 => {
                                actions.push(UiAction::OpenSettings);
                                phase = Some("settings sheet");
                            }
                            2 => {
                                let mut pt = POINT { x: w as i32 / 2, y: h as i32 / 2 };
                                let _ = ClientToScreen(hwnd, &mut pt);
                                post(WM_MOUSEWHEEL, (-120i16 as u16 as usize) << 16, ((pt.y as isize) << 16) | (pt.x as isize & 0xffff));
                            }
                            3 => {
                                let _ = SetWindowPos(hwnd, None, 0, 0, 1280, 760, SWP_NOMOVE | SWP_NOZORDER);
                                phase = Some("settings sheet (after resize)");
                            }
                            4 => {
                                post(WM_KEYDOWN, VK_ESCAPE.0 as usize, 0);
                                phase = Some("bar visible");
                            }
                            5 => {
                                post(WM_KEYDOWN, VK_F3.0 as usize, 0);
                                post(WM_KEYDOWN, VK_F9.0 as usize, 0);
                                phase = Some("bar + stats + stopwatch");
                            }
                            6 => {
                                actions.push(UiAction::ToggleFullscreen);
                                phase = Some("full screen: bar + stats + stopwatch");
                            }
                            7 => actions.push(UiAction::ToggleFullscreen),
                            8 => phase = Some("idle: bar auto-hides"),
                            9 => {
                                post(WM_KEYDOWN, VK_F3.0 as usize, 0);
                                post(WM_KEYDOWN, VK_F9.0 as usize, 0);
                                phase = Some("playing (nothing visible)");
                            }
                            10 => ui.toast("Auto test finished", now),
                            _ => {
                                let _ = DestroyWindow(hwnd);
                            }
                        }
                        if let Some(name) = phase {
                            phases.push((name, vec![], vec![], 0));
                        }
                        auto_step += 1;
                    }
                }
                for e in events {
                    match e {
                        Ev::Move(x, y) => {
                            ui.on_mouse_move(x, y, now);
                            if let Some(a) = ui.take_action() {
                                actions.push(a);
                            }
                        }
                        Ev::Button(x, y, d) => actions.extend(ui.on_mouse_button(x, y, d, now)),
                        Ev::Wheel(x, y, d) => actions.extend(ui.on_mouse_wheel(x, y, d, now)),
                        Ev::Leave => ui.on_mouse_leave(now),
                        Ev::Size => resized = true,
                        Ev::Key(vk) => {
                            let Some(k) = map_key(vk) else { continue };
                            let m = mods();
                            if let Some(a) = ui.on_key(k, m, now) {
                                actions.push(a);
                            } else if let Some(hk) = fake.hk.lookup(m, k) {
                                actions.push(UiAction::Hotkey(hk));
                            } else if m == Mods::default() {
                                match k {
                                    Key::Char('T') => ui.toast("Hello from Zero", now),
                                    Key::Char('D') => {
                                        theme_override = match theme_override {
                                            None => Some(!system_dark_mode()),
                                            Some(d) if d != system_dark_mode() => Some(!d),
                                            _ => None,
                                        };
                                        ui.toast(
                                            match theme_override {
                                                None => "Appearance: system",
                                                Some(true) => "Appearance: dark",
                                                Some(false) => "Appearance: light",
                                            },
                                            now,
                                        );
                                    }
                                    Key::Char('B') => scene = (scene + 1) % 3,
                                    Key::Char('N') => {
                                        fake.status = if fake.status.is_empty() { "No signal".into() } else { String::new() };
                                    }
                                    Key::Escape if fullscreen => toggle_fs = true,
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                for a in actions {
                    let (fs, quit) = fake.apply(&mut ui, &a, now);
                    toggle_fs |= fs;
                    if quit {
                        let _ = DestroyWindow(hwnd);
                    }
                }
                if toggle_fs {
                    fullscreen = !fullscreen;
                    fake.fullscreen = fullscreen;
                    set_fullscreen(hwnd, fullscreen, &mut saved);
                    resized = true;
                }
                if resized {
                    let (nw, nh) = client_size(hwnd);
                    if nw > 0 && nh > 0 && (nw, nh) != (w, h) {
                        ui.release_targets();
                        drop(rtv.take());
                        sc.ResizeBuffers(0, nw, nh, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
                        rtv = Some(gpu.rtv(&sc)?);
                        w = nw;
                        h = nh;
                    }
                }
                let vis = ui.cursor_visible(now);
                CURSOR.set(vis);
                if vis != cursor_shown {
                    cursor_shown = vis;
                    SetCursor(if vis { LoadCursorW(None, IDC_ARROW).ok() } else { None });
                }
                if w == 0 || h == 0 || IsIconic(hwnd).as_bool() {
                    std::thread::sleep(std::time::Duration::from_millis(16));
                    continue;
                }
                let dark = theme_override.unwrap_or_else(system_dark_mode);
                let scale = GetDpiForWindow(hwnd) as f32 / 96.0;
                gpu.draw_video(rtv.as_ref().unwrap(), w, h, now as f32 / 1e9, scene);
                let st = fake.state(now, w, h, scale, dark);
                if let Some(ph) = phases.last_mut() {
                    ph.3 += 1;
                }
                if ui.needs_draw(&st) {
                    // Blocking GPU timing every 8th frame keeps the demo smooth (every frame in --auto).
                    if auto || cpu.len().is_multiple_of(8) {
                        let mut r = Ok(());
                        let g = gpu.time_gpu(|| r = ui.draw(&sc, &st));
                        r?;
                        gpu_ms.push(g);
                        if let Some(ph) = phases.last_mut() {
                            ph.2.push(g);
                        }
                    } else {
                        ui.draw(&sc, &st)?;
                    }
                    cpu.push(ui.last_draw_cpu_us() as f64 / 1000.0);
                    if let Some(ph) = phases.last_mut() {
                        ph.1.push(ui.last_draw_cpu_us() as f64 / 1000.0);
                    }
                }
                let _ = sc.Present(1, DXGI_PRESENT(0));
                if !auto && last_report.elapsed().as_secs_f64() >= 2.0 && !cpu.is_empty() {
                    let (ca, _, cp) = stats_of(&mut cpu);
                    let (ga, _, gp) = stats_of(&mut gpu_ms);
                    println!(
                        "ui: {} draws  cpu avg {:.3} ms p99 {:.3} ms | gpu avg {:.3} ms p99 {:.3} ms{}",
                        cpu.len(),
                        ca,
                        cp,
                        ga,
                        gp,
                        if ui.settings_open() { "  [sheet open]" } else { "" }
                    );
                    cpu.clear();
                    gpu_ms.clear();
                    last_report = Instant::now();
                }
            }
            if auto {
                println!("\n--auto: real window, flip-discard swap chain, vsync ({} build)", if cfg!(debug_assertions) { "debug" } else { "release" });
                println!("{:<40} {:>7} {:>7} {:>9} {:>9} {:>9} {:>9}", "phase", "frames", "ui draws", "cpu avg", "cpu p99", "gpu avg", "gpu p99");
                for (name, c, g, frames) in &mut phases {
                    let n = c.len();
                    let (ca, _, cp) = stats_of(c);
                    let (ga, _, gp) = stats_of(g);
                    println!("{:<40} {:>7} {:>7} {:>7.3}ms {:>7.3}ms {:>7.3}ms {:>7.3}ms", name, frames, n, ca, cp, ga, gp);
                }
            }
        }
        Ok(())
    }

    pub fn main() -> Result<()> {
        let args: Vec<String> = std::env::args().collect();
        if let Some(i) = args.iter().position(|a| a == "--png") {
            let dir = args.get(i + 1).cloned().unwrap_or_else(|| "ui_png".into());
            let gap = args.iter().position(|a| a == "--gap-ms").and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok()).unwrap_or(0);
            return png_mode(&dir, gap);
        }
        window_mode(args.iter().any(|a| a == "--auto"))
    }
}
