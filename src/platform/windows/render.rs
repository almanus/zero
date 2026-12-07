//! D3D11 flip-model renderer (YUY2/NV12 upload, BT.709 shader conversion, scaling, sharpen).
//! OWNER: Windows video agent.
//!
//! * Device with BGRA support (the Direct2D UI draws into the same back buffer).
//! * Swap chain: FLIP_DISCARD, 2 buffers, ALLOW_TEARING | FRAME_LATENCY_WAITABLE_OBJECT,
//!   max frame latency 1. Tearing mode presents with `Present(0, ALLOW_TEARING)` the moment a
//!   frame is ready; VSync mode waits on the waitable object, then `Present(1, 0)`.
//! * Upload: exactly one copy from the locked IMF buffer into a dynamic texture
//!   (Map WRITE_DISCARD, default) or a default texture via UpdateSubresource (`ZERO_UPLOAD=update`).
//! * One draw: viewport = destination rect, single-pass YCbCr -> RGB shader (shaders.hlsl).
use super::capture::{Frame, FrameInfo};
use crate::core::config::{ColorRange, PresentMode, Scaling};
use crate::core::modes::PixelFormat;
use std::collections::HashMap;
use std::ffi::CString;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, HWND, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SHADER_MACRO, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::WaitForSingleObjectEx;
use windows::core::{BOOL, Interface, PCSTR, Result};

const SHADER_SRC: &str = include_str!("shaders.hlsl");

pub const DXGI_DEVICE_LOST: [i32; 3] = [DXGI_ERROR_DEVICE_REMOVED.0, DXGI_ERROR_DEVICE_RESET.0, DXGI_ERROR_DEVICE_HUNG.0];

#[derive(Clone, Debug, PartialEq)]
pub struct RenderParams {
    pub present: PresentMode,
    pub range: ColorRange,
    pub scaling: Scaling,
    pub sharpen: f32,
    /// Lossless Scaling upscale modes: draw the capture 1:1 (nearest), centered.
    pub one_to_one: bool,
    /// Lossless Scaling: never present a captured frame twice (no UI-only redraws).
    pub present_once: bool,
}

impl Default for RenderParams {
    fn default() -> Self {
        RenderParams { present: PresentMode::Tearing, range: ColorRange::Auto, scaling: Scaling::Linear, sharpen: 0.0, one_to_one: false, present_once: false }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadMethod {
    /// Dynamic texture, Map(WRITE_DISCARD) + memcpy.
    MapDiscard,
    /// Default texture, UpdateSubresource straight from the IMF buffer.
    UpdateSubresource,
}

impl UploadMethod {
    pub fn from_env() -> UploadMethod {
        match std::env::var("ZERO_UPLOAD").map(|s| s.to_ascii_lowercase()) {
            Ok(s) if s.starts_with("update") => UploadMethod::UpdateSubresource,
            _ => UploadMethod::MapDiscard,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            UploadMethod::MapDiscard => "Map(WRITE_DISCARD)",
            UploadMethod::UpdateSubresource => "UpdateSubresource",
        }
    }
}

/// Destination rectangle + filter for one draw.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Dest {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    /// 0 bilinear, 1 nearest, 2 sharp bilinear.
    pub filter: i32,
    pub prescale: f32,
}

/// Aspect-correct placement of a `sw`x`sh` source in a `dw`x`dh` target.
pub fn dest_rect(sw: u32, sh: u32, dw: u32, dh: u32, scaling: Scaling, one_to_one: bool) -> Dest {
    let (sw, sh, dw, dh) = (sw.max(1) as f64, sh.max(1) as f64, dw.max(1) as f64, dh.max(1) as f64);
    let fit = (dw / sw).min(dh / sh);
    let place = |w: f64, h: f64, filter: i32, prescale: f32| {
        let (w, h) = (w.round() as i32, h.round() as i32);
        let f = if w == sw as i32 && h == sh as i32 { 1 } else { filter };
        Dest { x: (dw as i32 - w) / 2, y: (dh as i32 - h) / 2, w, h, filter: f, prescale }
    };
    if one_to_one && fit >= 1.0 {
        return place(sw, sh, 1, 1.0);
    }
    match scaling {
        Scaling::Integer if fit >= 1.0 => {
            let k = fit.floor();
            place(sw * k, sh * k, 1, 1.0)
        }
        Scaling::Nearest => place(sw * fit, sh * fit, 1, 1.0),
        Scaling::Sharp => place(sw * fit, sh * fit, 2, fit.floor().max(1.0) as f32),
        _ => place(sw * fit, sh * fit, 0, 1.0),
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq)]
struct Cb {
    src: [f32; 2],
    dst: [f32; 2],
    y_off: f32,
    y_scale: f32,
    c_scale: f32,
    sharpen: f32,
    prescale: [f32; 2],
    filter: i32,
    uyvy: i32,
}

struct VideoTex {
    info: FrameInfo,
    method: UploadMethod,
    packed: bool,
    tex0: ID3D11Texture2D,
    srv0: ID3D11ShaderResourceView,
    tex1: Option<ID3D11Texture2D>,
    srv1: Option<ID3D11ShaderResourceView>,
}

pub struct SwapChain {
    pub sc: IDXGISwapChain1,

    waitable: HANDLE,
    rtv: Option<ID3D11RenderTargetView>,
    pub width: u32,
    pub height: u32,
    pub tearing_supported: bool,
    flags: DXGI_SWAP_CHAIN_FLAG,
    acquired: bool,
}

impl Drop for SwapChain {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.waitable);
        }
    }
}

pub struct Renderer {
    pub device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    pub swap: Option<SwapChain>,
    vs: ID3D11VertexShader,
    ps: HashMap<(bool, bool), ID3D11PixelShader>,
    cb: ID3D11Buffer,
    last_cb: Option<Cb>,
    sampler: ID3D11SamplerState,
    video: Option<VideoTex>,
    pub method: UploadMethod,
    upload_ns_sum: u64,
    upload_count: u64,
    auto_full: bool,
    pub adapter_name: String,
}

fn compile(entry: &str, target: &str, defines: &[(&str, &str)]) -> std::result::Result<Vec<u8>, String> {
    let names: Vec<(CString, CString)> = defines.iter().map(|(n, v)| (CString::new(*n).unwrap(), CString::new(*v).unwrap())).collect();
    let mut macros: Vec<D3D_SHADER_MACRO> = names.iter().map(|(n, v)| D3D_SHADER_MACRO { Name: PCSTR(n.as_ptr() as _), Definition: PCSTR(v.as_ptr() as _) }).collect();
    macros.push(D3D_SHADER_MACRO { Name: PCSTR::null(), Definition: PCSTR::null() });
    let entry_c = CString::new(entry).unwrap();
    let target_c = CString::new(target).unwrap();
    let mut code: Option<ID3DBlob> = None;
    let mut errs: Option<ID3DBlob> = None;
    let r = unsafe {
        D3DCompile(
            SHADER_SRC.as_ptr() as _,
            SHADER_SRC.len(),
            PCSTR(c"shaders.hlsl".as_ptr() as _),
            Some(macros.as_ptr()),
            None,
            PCSTR(entry_c.as_ptr() as _),
            PCSTR(target_c.as_ptr() as _),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errs),
        )
    };
    let blob_bytes = |b: &ID3DBlob| unsafe { std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec() };
    match (r, code) {
        (Ok(()), Some(c)) => Ok(blob_bytes(&c)),
        (r, _) => Err(format!("shader {entry} failed: {:?} {}", r.err(), errs.map(|e| String::from_utf8_lossy(&blob_bytes(&e)).into_owned()).unwrap_or_default())),
    }
}

fn to_err(s: String) -> windows::core::Error {
    windows::core::Error::new(windows::Win32::Foundation::E_FAIL, s)
}

#[inline]
unsafe fn copy_plane(dst: *mut u8, dst_pitch: usize, src: &[u8], src_pitch: usize, row_bytes: usize, rows: usize) {
    let rows = rows.min(if src_pitch == 0 { 0 } else { (src.len() + src_pitch - row_bytes) / src_pitch });
    unsafe {
        if dst_pitch == row_bytes && src_pitch == row_bytes {
            std::ptr::copy_nonoverlapping(src.as_ptr(), dst, row_bytes * rows);
        } else {
            for r in 0..rows {
                std::ptr::copy_nonoverlapping(src.as_ptr().add(r * src_pitch), dst.add(r * dst_pitch), row_bytes);
            }
        }
    }
}

impl Renderer {
    /// Create the device and shaders; with `hwnd` also the flip-model swap chain.
    pub fn new(hwnd: Option<HWND>) -> Result<Renderer> {
        unsafe {
            let levels: [D3D_FEATURE_LEVEL; 4] = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_10_0];
            let mut device: Option<ID3D11Device> = None;
            let mut ctx: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )?;
            let device = device.unwrap();
            let ctx = ctx.unwrap();
            let dxgi_dev: IDXGIDevice1 = device.cast()?;
            let _ = dxgi_dev.SetMaximumFrameLatency(1);
            let adapter_name = dxgi_dev
                .GetAdapter()
                .and_then(|a| a.GetDesc())
                .map(|d| String::from_utf16_lossy(&d.Description).trim_end_matches('\0').to_string())
                .unwrap_or_default();

            let vs_code = compile("vs_main", "vs_5_0", &[("PACKED422", "1"), ("SHARPEN", "0")]).map_err(to_err)?;
            let mut vs = None;
            device.CreateVertexShader(&vs_code, None, Some(&mut vs))?;

            let cbd = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<Cb>().next_multiple_of(16) as u32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            let mut cb = None;
            device.CreateBuffer(&cbd, None, Some(&mut cb))?;

            let sd = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: f32::MAX,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                ..Default::default()
            };
            let mut sampler = None;
            device.CreateSamplerState(&sd, Some(&mut sampler))?;

            let mut r = Renderer {
                device,
                ctx,
                swap: None,
                vs: vs.unwrap(),
                ps: HashMap::new(),
                cb: cb.unwrap(),
                last_cb: None,
                sampler: sampler.unwrap(),
                video: None,
                method: UploadMethod::from_env(),
                upload_ns_sum: 0,
                auto_full: false,
                upload_count: 0,
                adapter_name,
            };
            // Precompile the two common variants so the first frame does not hitch.
            r.pixel_shader(true, false)?;
            r.pixel_shader(false, false)?;
            if let Some(h) = hwnd {
                r.create_swapchain(h)?;
            }
            Ok(r)
        }
    }

    fn pixel_shader(&mut self, packed: bool, sharpen: bool) -> Result<ID3D11PixelShader> {
        if let Some(p) = self.ps.get(&(packed, sharpen)) {
            return Ok(p.clone());
        }
        let code = compile("ps_main", "ps_5_0", &[("PACKED422", if packed { "1" } else { "0" }), ("SHARPEN", if sharpen { "1" } else { "0" })]).map_err(to_err)?;
        let mut ps = None;
        unsafe { self.device.CreatePixelShader(&code, None, Some(&mut ps))? };
        let ps = ps.unwrap();
        self.ps.insert((packed, sharpen), ps.clone());
        Ok(ps)
    }

    fn create_swapchain(&mut self, hwnd: HWND) -> Result<()> {
        unsafe {
            let dxgi_dev: IDXGIDevice = self.device.cast()?;
            let factory: IDXGIFactory2 = dxgi_dev.GetAdapter()?.GetParent()?;
            let tearing_supported = factory
                .cast::<IDXGIFactory5>()
                .map(|f5| {
                    let mut allow = BOOL(0);
                    f5.CheckFeatureSupport(DXGI_FEATURE_PRESENT_ALLOW_TEARING, &mut allow as *mut BOOL as *mut _, std::mem::size_of::<BOOL>() as u32).is_ok()
                        && allow.as_bool()
                })
                .unwrap_or(false);
            let mut flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;
            if tearing_supported {
                flags |= DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING;
            }
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: 0,
                Height: 0,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_NONE,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: flags.0 as u32,
            };
            let sc = factory.CreateSwapChainForHwnd(&self.device, hwnd, &desc, None, None)?;
            // Never let DXGI switch to exclusive fullscreen on Alt+Enter (Lossless Scaling needs a window).
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER | DXGI_MWA_NO_WINDOW_CHANGES);
            let sc2: IDXGISwapChain2 = sc.cast()?;
            sc2.SetMaximumFrameLatency(1)?;
            let waitable = sc2.GetFrameLatencyWaitableObject();
            let d = sc.GetDesc1()?;
            self.swap = Some(SwapChain { sc, waitable, rtv: None, width: d.Width, height: d.Height, tearing_supported, flags, acquired: false });
            Ok(())
        }
    }

    /// Resize the swap chain buffers (caller must have released UI references first).
    pub fn resize(&mut self, w: u32, h: u32) -> Result<()> {
        let ctx = self.ctx.clone();
        if let Some(s) = self.swap.as_mut() {
            if w == 0 || h == 0 || (w == s.width && h == s.height) {
                return Ok(());
            }
            s.rtv = None;
            unsafe {
                ctx.OMSetRenderTargets(None, None);
                ctx.Flush();
                s.sc.ResizeBuffers(0, w, h, DXGI_FORMAT_UNKNOWN, s.flags)?;
                let d = s.sc.GetDesc1()?;
                s.width = d.Width;
                s.height = d.Height;
            }
        }
        Ok(())
    }

    pub fn target_size(&self) -> (u32, u32) {
        self.swap.as_ref().map(|s| (s.width, s.height)).unwrap_or((0, 0))
    }

    /// Wait (once per present) until the swap chain can take a new frame. With tearing in
    /// independent flip this returns immediately; when composed or in VSync mode it paces to
    /// the display. Call right before taking the newest frame from the mailbox.
    pub fn wait_ready(&mut self, timeout_ms: u32) {
        if let Some(s) = self.swap.as_mut() {
            if !s.acquired {
                s.acquired = unsafe { WaitForSingleObjectEx(s.waitable, timeout_ms, true) } == WAIT_OBJECT_0;
            }
        }
    }

    pub fn has_video(&self) -> bool {
        self.video.is_some()
    }

    pub fn video_info(&self) -> Option<FrameInfo> {
        self.video.as_ref().map(|v| v.info)
    }

    fn ensure_textures(&mut self, info: &FrameInfo) -> Result<()> {
        if let Some(v) = &self.video {
            if v.info.format == info.format && v.info.width == info.width && v.info.height == info.height && v.method == self.method {
                return Ok(());
            }
        }
        self.video = None;
        let packed = matches!(info.format, PixelFormat::Yuy2 | PixelFormat::Uyvy);
        let (usage, cpu) = match self.method {
            UploadMethod::MapDiscard => (D3D11_USAGE_DYNAMIC, D3D11_CPU_ACCESS_WRITE.0 as u32),
            UploadMethod::UpdateSubresource => (D3D11_USAGE_DEFAULT, 0),
        };
        let mk = |w: u32, h: u32, fmt: DXGI_FORMAT| -> Result<(ID3D11Texture2D, ID3D11ShaderResourceView)> {
            let d = D3D11_TEXTURE2D_DESC {
                Width: w.max(1),
                Height: h.max(1),
                MipLevels: 1,
                ArraySize: 1,
                Format: fmt,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: usage,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: cpu,
                MiscFlags: 0,
            };
            unsafe {
                let mut t = None;
                self.device.CreateTexture2D(&d, None, Some(&mut t))?;
                let t = t.unwrap();
                let mut v = None;
                self.device.CreateShaderResourceView(&t, None, Some(&mut v))?;
                Ok((t, v.unwrap()))
            }
        };
        let vt = if packed {
            let (t0, s0) = mk(info.width / 2, info.height, DXGI_FORMAT_R8G8B8A8_UNORM)?;
            VideoTex { info: *info, method: self.method, packed, tex0: t0, srv0: s0, tex1: None, srv1: None }
        } else if info.format == PixelFormat::Nv12 {
            let (t0, s0) = mk(info.width, info.height, DXGI_FORMAT_R8_UNORM)?;
            let (t1, s1) = mk(info.width.div_ceil(2), info.height.div_ceil(2), DXGI_FORMAT_R8G8_UNORM)?;
            VideoTex { info: *info, method: self.method, packed, tex0: t0, srv0: s0, tex1: Some(t1), srv1: Some(s1) }
        } else {
            return Err(to_err(format!("unsupported frame format {:?}", info.format)));
        };
        crate::zlog!("render: video textures {:?} {}x{} via {}", info.format, info.width, info.height, self.method.name());
        self.video = Some(vt);
        Ok(())
    }

    /// The single copy: locked IMF buffer -> GPU texture(s). Returns the CPU time it took.
    pub fn upload(&mut self, frame: &Frame) -> Result<u64> {
        let t0 = crate::core::clock::now_ns();
        self.ensure_textures(&frame.info)?;
        let lock = frame.lock()?;
        let v = self.video.as_ref().unwrap();
        let info = v.info;
        unsafe {
            let p0 = lock.plane0();
            let (row0, rows0) = if v.packed { (info.width as usize * 2, info.height as usize) } else { (info.width as usize, info.height as usize) };
            match v.method {
                UploadMethod::MapDiscard => {
                    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                    self.ctx.Map(&v.tex0, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))?;
                    copy_plane(m.pData as *mut u8, m.RowPitch as usize, p0, lock.pitch, row0, rows0);
                    self.ctx.Unmap(&v.tex0, 0);
                    if let (Some(t1), Some(p1)) = (&v.tex1, lock.plane1()) {
                        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                        self.ctx.Map(t1, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))?;
                        copy_plane(m.pData as *mut u8, m.RowPitch as usize, p1, lock.pitch, info.width.div_ceil(2) as usize * 2, info.height.div_ceil(2) as usize);
                        self.ctx.Unmap(t1, 0);
                    }
                }
                UploadMethod::UpdateSubresource => {
                    if p0.len() >= lock.pitch * (rows0 - 1) + row0 {
                        self.ctx.UpdateSubresource(&v.tex0, 0, None, p0.as_ptr() as _, lock.pitch as u32, 0);
                    }
                    if let (Some(t1), Some(p1)) = (&v.tex1, lock.plane1()) {
                        self.ctx.UpdateSubresource(t1, 0, None, p1.as_ptr() as _, lock.pitch as u32, 0);
                    }
                }
            }
        }
        drop(lock);
        let dt = crate::core::clock::now_ns() - t0;
        self.upload_ns_sum += dt;
        self.upload_count += 1;
        Ok(dt)
    }

    /// Average upload CPU time (ms) since the last call.
    pub fn take_upload_avg_ms(&mut self) -> Option<f64> {
        if self.upload_count == 0 {
            return None;
        }
        let v = self.upload_ns_sum as f64 / self.upload_count as f64 / 1e6;
        self.upload_ns_sum = 0;
        self.upload_count = 0;
        Some(v)
    }

    /// "Auto" follows what the signal detector measured (`set_auto_full_range`).
    pub fn set_auto_full_range(&mut self, full: bool) {
        if self.auto_full != full {
            self.auto_full = full;
            self.last_cb = None; // force a constant-buffer update
        }
    }

    pub fn auto_full_range(&self) -> bool {
        self.auto_full
    }

    fn range_consts(&self, range: ColorRange) -> (f32, f32, f32) {
        let full = match range {
            ColorRange::Full => true,
            ColorRange::Limited => false,
            ColorRange::Auto => self.auto_full,
        };
        if full { (0.0, 1.0, 1.0) } else { (16.0 / 255.0, 255.0 / 219.0, 255.0 / 224.0) }
    }

    fn draw_into(&mut self, rtv: &ID3D11RenderTargetView, d: Dest, range: ColorRange, sharpen: f32) -> Result<()> {
        let Some(v) = self.video.as_ref() else { return Ok(()) };
        let (packed, uyvy) = (v.packed, v.info.format == PixelFormat::Uyvy);
        let (sw, sh) = (v.info.width as f32, v.info.height as f32);
        let srvs = [Some(v.srv0.clone()), v.srv1.clone()];
        let use_sharpen = sharpen > 0.001;
        let ps = self.pixel_shader(packed, use_sharpen)?;
        let (y_off, y_scale, c_scale) = self.range_consts(range);
        let cb = Cb {
            src: [sw, sh],
            dst: [d.w as f32, d.h as f32],
            y_off,
            y_scale,
            c_scale,
            sharpen,
            prescale: [d.prescale, d.prescale],
            filter: d.filter,
            uyvy: uyvy as i32,
        };
        unsafe {
            if self.last_cb != Some(cb) {
                self.ctx.UpdateSubresource(&self.cb, 0, None, &cb as *const Cb as _, 0, 0);
                self.last_cb = Some(cb);
            }
            self.ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            self.ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: d.x as f32,
                TopLeftY: d.y as f32,
                Width: d.w as f32,
                Height: d.h as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
            // Direct2D shares this immediate context and leaves its own state behind: re-set
            // the complete pipeline every draw (all cheap state calls).
            self.ctx.RSSetState(None);
            self.ctx.OMSetBlendState(None, None, 0xffff_ffff);
            self.ctx.OMSetDepthStencilState(None, 0);
            self.ctx.IASetInputLayout(None);
            self.ctx.IASetVertexBuffers(0, 1, Some(&None), Some(&0), Some(&0));
            self.ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.ctx.GSSetShader(None, None);
            self.ctx.HSSetShader(None, None);
            self.ctx.DSSetShader(None, None);
            self.ctx.VSSetShader(&self.vs, None);
            self.ctx.PSSetShader(&ps, None);
            self.ctx.PSSetShaderResources(0, Some(&srvs));
            self.ctx.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            self.ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            self.ctx.Draw(3, 0);
        }
        Ok(())
    }

    /// Draw the current video texture (or black) into the back buffer. Returns the video rect.
    pub fn draw_frame(&mut self, p: &RenderParams) -> Result<[f32; 4]> {
        let Some(s) = self.swap.as_mut() else { return Ok([0.0; 4]) };
        if s.rtv.is_none() {
            unsafe {
                let bb: ID3D11Texture2D = s.sc.GetBuffer(0)?;
                let mut rtv = None;
                self.device.CreateRenderTargetView(&bb, None, Some(&mut rtv))?;
                s.rtv = rtv;
            }
        }
        let rtv = s.rtv.clone().unwrap();
        let (tw, th) = (s.width, s.height);
        let Some(info) = self.video_info() else {
            unsafe { self.ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]) };
            return Ok([0.0, 0.0, tw as f32, th as f32]);
        };
        let d = dest_rect(info.width, info.height, tw, th, p.scaling, p.one_to_one);
        if d.x > 0 || d.y > 0 || d.w < tw as i32 || d.h < th as i32 {
            unsafe { self.ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]) };
        }
        self.draw_into(&rtv, d, p.range, p.sharpen)?;
        Ok([d.x as f32, d.y as f32, d.w as f32, d.h as f32])
    }

    /// Present. Tearing: Present(0, ALLOW_TEARING). VSync: Present(1, 0).
    pub fn present(&mut self, mode: PresentMode) -> windows::core::HRESULT {
        let Some(s) = self.swap.as_mut() else { return windows::core::HRESULT(0) };
        s.acquired = false;
        unsafe {
            match mode {
                PresentMode::Tearing if s.tearing_supported => s.sc.Present(0, DXGI_PRESENT_ALLOW_TEARING),
                PresentMode::Tearing => s.sc.Present(0, DXGI_PRESENT(0)),
                PresentMode::Vsync => s.sc.Present(1, DXGI_PRESENT(0)),
            }
        }
    }

    /// How DWM showed the last presents (IDXGISwapChainMedia): "independent flip" means no
    /// composition (the lowest-latency path), "composed" means DWM copies/composites.
    pub fn presentation_mode(&self) -> String {
        let Some(s) = &self.swap else { return "offscreen".into() };
        let Ok(m) = s.sc.cast::<IDXGISwapChainMedia>() else { return "unknown".into() };
        let mut st = DXGI_FRAME_STATISTICS_MEDIA::default();
        match unsafe { m.GetFrameStatisticsMedia(&mut st) } {
            Ok(()) => match st.CompositionMode {
                DXGI_FRAME_PRESENTATION_MODE_COMPOSED => "composed by DWM".into(),
                DXGI_FRAME_PRESENTATION_MODE_OVERLAY => "hardware overlay (MPO)".into(),
                DXGI_FRAME_PRESENTATION_MODE_NONE => "independent flip (no composition)".into(),
                DXGI_FRAME_PRESENTATION_MODE_COMPOSITION_FAILURE => "composition failure".into(),
                other => format!("mode {}", other.0),
            },
            Err(e) => format!("n/a ({:#010x})", e.code().0 as u32),
        }
    }

    /// Swap-chain description for the stats overlay.
    pub fn swap_info(&self) -> String {
        match &self.swap {
            Some(s) => format!(
                "Swap chain: flip-discard x2 {}x{} BGRA8, waitable, max latency 1, tearing {}",
                s.width,
                s.height,
                if s.tearing_supported { "supported" } else { "NOT supported" }
            ),
            None => "Swap chain: none (offscreen)".into(),
        }
    }

    /// Render the current video frame at native resolution (colour converted, no scaling or
    /// sharpening) and read it back as tightly packed BGRA. Not for the hot path.
    pub fn snapshot_bgra(&mut self, range: ColorRange) -> Result<(u32, u32, Vec<u8>)> {
        let info = self.video_info().ok_or_else(|| to_err("no video frame yet".into()))?;
        let (w, h) = (info.width, info.height);
        unsafe {
            let mut d = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex = None;
            self.device.CreateTexture2D(&d, None, Some(&mut tex))?;
            let tex = tex.unwrap();
            let mut rtv = None;
            self.device.CreateRenderTargetView(&tex, None, Some(&mut rtv))?;
            let rtv = rtv.unwrap();
            self.draw_into(&rtv, Dest { x: 0, y: 0, w: w as i32, h: h as i32, filter: 1, prescale: 1.0 }, range, 0.0)?;
            d.Usage = D3D11_USAGE_STAGING;
            d.BindFlags = 0;
            d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut staging = None;
            self.device.CreateTexture2D(&d, None, Some(&mut staging))?;
            let staging = staging.unwrap();
            self.ctx.CopyResource(&staging, &tex);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            let mut out = vec![0u8; (w * h * 4) as usize];
            copy_plane(
                out.as_mut_ptr(),
                (w * 4) as usize,
                std::slice::from_raw_parts(m.pData as *const u8, m.RowPitch as usize * h as usize),
                m.RowPitch as usize,
                (w * 4) as usize,
                h as usize,
            );
            self.ctx.Unmap(&staging, 0);
            // Swap-chain RTV binding is restored on the next draw_frame.
            Ok((w, h, out))
        }
    }

    /// Forget all GPU objects tied to the back buffer (before Ui::release_targets / resize).
    pub fn release_back_buffer(&mut self) {
        if let Some(s) = self.swap.as_mut() {
            s.rtv = None;
        }
        unsafe {
            self.ctx.OMSetRenderTargets(None, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fit_1080p_on_1440p() {
        let d = dest_rect(1920, 1080, 2560, 1440, Scaling::Linear, false);
        assert_eq!((d.x, d.y, d.w, d.h, d.filter), (0, 0, 2560, 1440, 0));
    }
    #[test]
    fn integer_letterboxes() {
        let d = dest_rect(1920, 1080, 2560, 1440, Scaling::Integer, false);
        assert_eq!((d.x, d.y, d.w, d.h, d.filter), (320, 180, 1920, 1080, 1));
        let d = dest_rect(1280, 720, 2560, 1440, Scaling::Integer, false);
        assert_eq!((d.w, d.h), (2560, 1440));
    }
    #[test]
    fn one_to_one_and_sharp() {
        let d = dest_rect(1920, 1080, 2560, 1440, Scaling::Linear, true);
        assert_eq!((d.x, d.y, d.w, d.h, d.filter), (320, 180, 1920, 1080, 1));
        let d = dest_rect(1280, 720, 2560, 1440, Scaling::Sharp, false);
        assert_eq!((d.w, d.h, d.filter, d.prescale), (2560, 1440, 2, 2.0));
        let d = dest_rect(1920, 1080, 2560, 1440, Scaling::Sharp, false);
        assert_eq!((d.filter, d.prescale), (2, 1.0));
    }
    /// Bands of BT.709 limited-range colours: white, black, red, blue (16 px each).
    fn band(x: u32) -> (u8, u8, u8) {
        match x / 16 {
            0 => (235, 128, 128),
            1 => (16, 128, 128),
            2 => (63, 102, 240),
            _ => (32, 240, 118),
        }
    }
    const EXPECT: [[u8; 3]; 4] = [[255, 255, 255], [0, 0, 0], [0, 0, 255], [255, 0, 0]]; // BGR

    fn check(img: &[u8], w: u32, label: &str) {
        for (i, exp) in EXPECT.iter().enumerate() {
            let x = i as u32 * 16 + 8;
            let p = &img[((4 * w + x) * 4) as usize..][..3];
            for c in 0..3 {
                assert!((p[c] as i32 - exp[c] as i32).abs() <= 4, "{label}: band {i} got {p:?} want {exp:?}");
            }
        }
    }

    #[test]
    fn gpu_yuv_to_rgb() {
        let _com = super::super::util::ComGuard::init_mta();
        let Ok(mut r) = Renderer::new(None) else {
            eprintln!("no hardware D3D11 device: skipping");
            return;
        };
        let (w, h) = (64u32, 8u32);
        // YUY2: Y0 U Y1 V, chroma from the even pixel.
        let mut yuy2 = Vec::new();
        for _y in 0..h {
            for x in (0..w).step_by(2) {
                let (y0, u, v) = band(x);
                let (y1, _, _) = band(x + 1);
                yuy2.extend_from_slice(&[y0, u, y1, v]);
            }
        }
        let info = FrameInfo { format: PixelFormat::Yuy2, width: w, height: h, alloc_height: h, stride: 0 };
        let f = Frame::synthetic(info, &yuy2).unwrap();
        r.upload(&f).unwrap();
        let (sw, sh, img) = r.snapshot_bgra(ColorRange::Limited).unwrap();
        assert_eq!((sw, sh), (w, h));
        check(&img, w, "YUY2");
        // NV12: Y plane then interleaved UV at half resolution.
        let mut nv12: Vec<u8> = (0..h).flat_map(|_| (0..w).map(|x| band(x).0)).collect();
        for _y in 0..h / 2 {
            for x in (0..w).step_by(2) {
                let (_, u, v) = band(x);
                nv12.extend_from_slice(&[u, v]);
            }
        }
        let info = FrameInfo { format: PixelFormat::Nv12, width: w, height: h, alloc_height: h, stride: 0 };
        let f = Frame::synthetic(info, &nv12).unwrap();
        r.upload(&f).unwrap();
        let (_, _, img) = r.snapshot_bgra(ColorRange::Limited).unwrap();
        check(&img, w, "NV12");
        // Full range: limited white (235) must stay 235.
        let (_, _, img) = r.snapshot_bgra(ColorRange::Full).unwrap();
        assert!((img[((4 * w + 8) * 4) as usize] as i32 - 235).abs() <= 2);
        // Same frame through the UpdateSubresource path.
        r.method = UploadMethod::UpdateSubresource;
        let f = Frame::synthetic(FrameInfo { format: PixelFormat::Yuy2, width: w, height: h, alloc_height: h, stride: 0 }, &yuy2).unwrap();
        r.upload(&f).unwrap();
        let (_, _, img) = r.snapshot_bgra(ColorRange::Limited).unwrap();
        check(&img, w, "YUY2 UpdateSubresource");
        // PNG encode round trip.
        let path = std::env::temp_dir().join(format!("zero_test_{}.png", std::process::id()));
        super::super::screenshot::save_png(&super::super::screenshot::Image { width: w, height: h, bgra: img }, &path).unwrap();
        assert!(std::fs::metadata(&path).map(|m| m.len() > 50).unwrap_or(false));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn pillarbox_4_3() {
        let d = dest_rect(1600, 1200, 2560, 1440, Scaling::Linear, false);
        assert_eq!((d.x, d.y, d.w, d.h), (320, 0, 1920, 1440));
    }
}

impl Drop for Renderer {
    /// Unbind everything and flush before the device and swap chain are released, so DXGI's
    /// deferred destruction cannot keep the old swap chain alive when a new one is created on
    /// the same window (device-lost recovery, LS window-mode changes).
    fn drop(&mut self) {
        unsafe {
            self.ctx.ClearState();
            self.ctx.Flush();
        }
    }
}
