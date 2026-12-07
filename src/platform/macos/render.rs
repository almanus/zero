//! Metal renderer on a dedicated thread.
//!
//! The thread sleeps on a dispatch semaphore signalled by the capture delegate. On wake it
//! takes the newest frame from the mailbox (never a queue), wraps the CVPixelBuffer planes as
//! Metal textures through CVMetalTextureCache (zero copy: the GPU reads the capture buffer's
//! IOSurface directly), encodes one render pass (clear = letterbox, one triangle with the
//! YCbCr->RGB + scaling shader, optional stopwatch overlay) and presents immediately.
//!
//! CAMetalLayer: maximumDrawableCount = 2, framebufferOnly, displaySyncEnabled = false in the
//! default "Instant" mode (present the moment the frame is ready, may tear) and true in VSync
//! mode. The CVMetalTextures of the last 3 frames are kept alive in a fixed ring so the GPU
//! never reads a recycled buffer, without allocating a completion block per frame.
use super::capture::{FOURCC_2VUY, FOURCC_420F, FOURCC_420V, FOURCC_ARGB, FOURCC_BGRA, FOURCC_YUVS, Frame};
use crate::core::clock;
use crate::core::config::{ColorRange, PresentMode, Scaling, VideoCfg};
use crate::core::stats::PresentTiming;
use crate::platform::CaptureSink;
use dispatch2::{DispatchRetained, DispatchSemaphore, DispatchTime};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::{CFRetained, CGSize};
use objc2_core_video::{
    CVMetalTexture, CVMetalTextureCache, CVMetalTextureGetTexture, CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType,
    CVPixelBufferGetWidth, kCVReturnSuccess,
};
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBlendFactor, MTLClearColor, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue, MTLCreateSystemDefaultDevice, MTLDevice, MTLDrawable,
    MTLFunction, MTLLibrary, MTLLoadAction, MTLPixelFormat, MTLPrimitiveType, MTLRenderCommandEncoder, MTLRenderPassDescriptor,
    MTLRenderPipelineDescriptor, MTLRenderPipelineState, MTLStoreAction, MTLTexture, MTLViewport,
};
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

const SHADER_SRC: &str = include_str!("shaders.metal");

type Pipeline = Retained<ProtocolObject<dyn MTLRenderPipelineState>>;

/// Wakes the render thread. Shared by every capture session of the app (the sink's `wake`).
pub struct Waker {
    sem: DispatchRetained<DispatchSemaphore>,
    active: AtomicBool,
}

impl Waker {
    pub fn new() -> Arc<Waker> {
        Arc::new(Waker { sem: DispatchSemaphore::new(0), active: AtomicBool::new(false) })
    }
    /// Called by the capture delegate after every mailbox put (lock-free unless a waiter sleeps).
    #[inline]
    pub fn wake(&self) {
        if self.active.load(Ordering::Relaxed) {
            self.sem.signal();
        }
    }
    fn wait_ns(&self, ns: u64) {
        self.sem.wait(DispatchTime::NOW.time(ns as i64));
    }
    fn drain(&self) {
        while self.sem.wait(DispatchTime::NOW) == 0 {}
    }
}

/// Settings the main thread changes while the render thread runs (atomics only).
pub struct RenderShared {
    scaling: AtomicU8,
    range: AtomicU8,
    sharpen_milli: AtomicU32,
    pub stopwatch: AtomicBool,
    redraw: AtomicBool,
    stop: AtomicBool,
    shot_req: AtomicBool,
    /// Filled by the render thread when a screenshot was requested.
    pub shot: Mutex<Option<Frame>>,
    /// Source size of the last presented frame, (w << 32) | h.
    pub last_src: AtomicU64,
    pub presented: AtomicU64,
}

impl RenderShared {
    pub fn new(v: &VideoCfg, stopwatch: bool) -> Arc<RenderShared> {
        let s = RenderShared {
            scaling: AtomicU8::new(0),
            range: AtomicU8::new(0),
            sharpen_milli: AtomicU32::new(0),
            stopwatch: AtomicBool::new(stopwatch),
            redraw: AtomicBool::new(true),
            stop: AtomicBool::new(false),
            shot_req: AtomicBool::new(false),
            shot: Mutex::new(None),
            last_src: AtomicU64::new(0),
            presented: AtomicU64::new(0),
        };
        s.apply(v);
        Arc::new(s)
    }
    pub fn apply(&self, v: &VideoCfg) {
        let sc = match v.scaling {
            Scaling::Linear => 0,
            Scaling::Integer => 1,
            Scaling::Sharp => 2,
            Scaling::Nearest => 3,
        };
        let r = match v.range {
            ColorRange::Auto => 0,
            ColorRange::Limited => 1,
            ColorRange::Full => 2,
        };
        self.scaling.store(sc, Ordering::Relaxed);
        self.range.store(r, Ordering::Relaxed);
        self.sharpen_milli.store((v.sharpen.clamp(0.0, 1.0) * 1000.0) as u32, Ordering::Relaxed);
        self.redraw.store(true, Ordering::Relaxed);
    }
    pub fn request_screenshot(&self) {
        self.shot_req.store(true, Ordering::Relaxed);
        self.redraw.store(true, Ordering::Relaxed);
    }
    pub fn source_size(&self) -> Option<(u32, u32)> {
        let v = self.last_src.load(Ordering::Relaxed);
        if v == 0 { None } else { Some(((v >> 32) as u32, v as u32)) }
    }
}

/// Device, queue, compiled pipelines and the texture cache. Created once per app run and
/// reused by every viewer window (no shader compile when the viewer reopens).
pub struct Gpu {
    pub device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    cache: CFRetained<CVMetalTextureCache>,
    p_packed: Pipeline,
    p_packed_rg: Pipeline,
    p_biplanar: Pipeline,
    p_rgb: Pipeline,
    p_overlay: Pipeline,
    /// Set once if the 4:2:2 texture formats are refused: use the RG8 fallback from then on.
    packed_fallback: AtomicBool,
}
// SAFETY: Metal devices, queues, pipeline states and CVMetalTextureCache are thread-safe.
unsafe impl Send for Gpu {}
unsafe impl Sync for Gpu {}

fn make_pipeline(
    device: &ProtocolObject<dyn MTLDevice>,
    lib: &ProtocolObject<dyn MTLLibrary>,
    vs: &ProtocolObject<dyn MTLFunction>,
    frag: &str,
    blend: bool,
) -> Result<Pipeline, String> {
    let f = lib.newFunctionWithName(&NSString::from_str(frag)).ok_or_else(|| format!("shader function {frag} missing"))?;
    let d = MTLRenderPipelineDescriptor::new();
    d.setVertexFunction(Some(vs));
    d.setFragmentFunction(Some(&f));
    // SAFETY: index 0 always exists.
    let ca = unsafe { d.colorAttachments().objectAtIndexedSubscript(0) };
    ca.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
    if blend {
        ca.setBlendingEnabled(true);
        ca.setSourceRGBBlendFactor(MTLBlendFactor::SourceAlpha);
        ca.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
        ca.setSourceAlphaBlendFactor(MTLBlendFactor::One);
        ca.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
    }
    device.newRenderPipelineStateWithDescriptor_error(&d).map_err(|e| format!("pipeline {frag}: {}", e.localizedDescription()))
}

impl Gpu {
    pub fn new() -> Result<Arc<Gpu>, String> {
        let device = MTLCreateSystemDefaultDevice().ok_or("no Metal device")?;
        let queue = device.newCommandQueue().ok_or("cannot create Metal command queue")?;
        let lib = device
            .newLibraryWithSource_options_error(&NSString::from_str(SHADER_SRC), None)
            .map_err(|e| format!("shader compile failed: {}", e.localizedDescription()))?;
        let vs = lib.newFunctionWithName(&NSString::from_str("vs_main")).ok_or("vs_main missing")?;
        let mut cache_ptr: *mut CVMetalTextureCache = std::ptr::null_mut();
        // SAFETY: valid device, out pointer to a local.
        let r = unsafe { CVMetalTextureCache::create(None, None, &device, None, NonNull::from(&mut cache_ptr)) };
        let cache_nn = NonNull::new(cache_ptr).filter(|_| r == kCVReturnSuccess).ok_or_else(|| format!("CVMetalTextureCacheCreate failed ({r})"))?;
        // SAFETY: Create rule: we own the reference.
        let cache = unsafe { CFRetained::from_raw(cache_nn) };
        Ok(Arc::new(Gpu {
            p_packed: make_pipeline(&device, &lib, &vs, "fs_packed", false)?,
            p_packed_rg: make_pipeline(&device, &lib, &vs, "fs_packed_rg", false)?,
            p_biplanar: make_pipeline(&device, &lib, &vs, "fs_biplanar", false)?,
            p_rgb: make_pipeline(&device, &lib, &vs, "fs_rgb", false)?,
            p_overlay: make_pipeline(&device, &lib, &vs, "fs_overlay", true)?,
            device,
            queue,
            cache,
            packed_fallback: AtomicBool::new(false),
        }))
    }

    fn texture(&self, pb: &CVPixelBuffer, fmt: MTLPixelFormat, w: usize, h: usize, plane: usize) -> Option<CFRetained<CVMetalTexture>> {
        let mut out: *mut CVMetalTexture = std::ptr::null_mut();
        // SAFETY: valid cache and buffer; out pointer to a local.
        let r = unsafe { CVMetalTextureCache::create_texture_from_image(None, &self.cache, pb, None, fmt, w, h, plane, NonNull::from(&mut out)) };
        if r != kCVReturnSuccess {
            return None;
        }
        // SAFETY: Create rule.
        NonNull::new(out).map(|p| unsafe { CFRetained::from_raw(p) })
    }
}

/// Configure a CAMetalLayer for the lowest latency presentation.
pub fn configure_layer(layer: &CAMetalLayer, gpu: &Gpu, present: PresentMode) {
    layer.setDevice(Some(&gpu.device));
    layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
    layer.setFramebufferOnly(true);
    layer.setMaximumDrawableCount(2);
    layer.setDisplaySyncEnabled(present == PresentMode::Vsync);
    layer.setAllowsNextDrawableTimeout(true);
    layer.setPresentsWithTransaction(false);
    layer.setOpaque(true);
}

pub fn set_present_mode(layer: &CAMetalLayer, present: PresentMode) {
    layer.setDisplaySyncEnabled(present == PresentMode::Vsync);
}

pub fn set_drawable_size(layer: &CAMetalLayer, w: f64, h: f64, scale: f64) {
    layer.setContentsScale(scale);
    layer.setDrawableSize(CGSize { width: w.max(1.0).round(), height: h.max(1.0).round() });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Packed,
    PackedRg,
    Biplanar,
    Rgb,
}

/// A frame plus its Metal textures, kept alive until the GPU has surely finished with it.
struct Held {
    frame: Frame,
    tex0: CFRetained<CVMetalTexture>,
    tex1: Option<CFRetained<CVMetalTexture>>,
    kind: Kind,
    w: usize,
    h: usize,
    pixfmt: u32,
}

fn wrap_frame(gpu: &Gpu, frame: Frame) -> Option<Held> {
    let pb = &*frame.pixbuf;
    let fmt = CVPixelBufferGetPixelFormatType(pb);
    let (w, h) = (CVPixelBufferGetWidth(pb), CVPixelBufferGetHeight(pb));
    let (kind, tex0, tex1) = match fmt {
        FOURCC_YUVS | FOURCC_2VUY => {
            let hw = if fmt == FOURCC_YUVS { MTLPixelFormat::GBGR422 } else { MTLPixelFormat::BGRG422 };
            let t = if gpu.packed_fallback.load(Ordering::Relaxed) { None } else { gpu.texture(pb, hw, w, h, 0) };
            match t {
                Some(t) => (Kind::Packed, t, None),
                None => {
                    if !gpu.packed_fallback.swap(true, Ordering::Relaxed) {
                        crate::zlog!("render: 4:2:2 Metal texture refused, using RG8 fallback path");
                    }
                    (Kind::PackedRg, gpu.texture(pb, MTLPixelFormat::RG8Unorm, w, h, 0)?, None)
                }
            }
        }
        FOURCC_420V | FOURCC_420F => {
            let y = gpu.texture(pb, MTLPixelFormat::R8Unorm, w, h, 0)?;
            let c = gpu.texture(pb, MTLPixelFormat::RG8Unorm, w.div_ceil(2), h.div_ceil(2), 1)?;
            (Kind::Biplanar, y, Some(c))
        }
        FOURCC_BGRA => (Kind::Rgb, gpu.texture(pb, MTLPixelFormat::BGRA8Unorm, w, h, 0)?, None),
        FOURCC_ARGB => return None,
        _ => return None,
    };
    Some(Held { frame, tex0, tex1, kind, w, h, pixfmt: fmt })
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Params {
    src_size: [f32; 2],
    dst_size: [f32; 2],
    sharp_scale: f32,
    sharpen: f32,
    mode: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct OverlayParams {
    size: [f32; 2],
    ms: u32,
    frame: u32,
}

/// Destination rectangle (x, y, w, h) in drawable pixels for a source of sw x sh.
fn place(scaling: u8, sw: f64, sh: f64, dw: f64, dh: f64) -> (f64, f64, f64, f64) {
    if sw <= 0.0 || sh <= 0.0 {
        return (0.0, 0.0, dw, dh);
    }
    let fit = (dw / sw).min(dh / sh);
    let k = if scaling == 1 && fit >= 1.0 { fit.floor() } else { fit };
    let (w, h) = (sw * k, sh * k);
    let (mut x, mut y) = ((dw - w) / 2.0, (dh - h) / 2.0);
    if scaling == 1 || scaling == 3 {
        x = x.floor();
        y = y.floor();
    }
    (x, y, w, h)
}

struct SendLayer(Retained<CAMetalLayer>);
// SAFETY: CAMetalLayer's nextDrawable is documented as callable from any thread; the main
// thread only touches size/sync properties, which CoreAnimation synchronises.
unsafe impl Send for SendLayer {}

pub struct Renderer {
    pub shared: Arc<RenderShared>,
    waker: Arc<Waker>,
    thread: Option<JoinHandle<()>>,
}

unsafe extern "C" {
    fn pthread_set_qos_class_self_np(qos: u32, relpri: i32) -> i32;
}
const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;

impl Renderer {
    pub fn start(
        gpu: Arc<Gpu>,
        layer: Retained<CAMetalLayer>,
        sink: Arc<CaptureSink<Frame>>,
        waker: Arc<Waker>,
        shared: Arc<RenderShared>,
    ) -> Renderer {
        waker.drain();
        waker.active.store(true, Ordering::Release);
        shared.stop.store(false, Ordering::Release);
        shared.redraw.store(true, Ordering::Release);
        let layer = SendLayer(layer);
        let (sh, wk) = (shared.clone(), waker.clone());
        let thread = std::thread::Builder::new()
            .name("zero-render".into())
            .spawn(move || {
                // SAFETY: plain pthread call on the current thread.
                unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
                let layer = layer;
                render_loop(&gpu, &layer.0, &sink, &wk, &sh);
            })
            .ok();
        waker.sem.signal();
        Renderer { shared, waker, thread }
    }

    pub fn request_redraw(&self) {
        self.shared.redraw.store(true, Ordering::Release);
        self.waker.sem.signal();
    }

    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.waker.active.store(false, Ordering::Release);
        self.waker.sem.signal();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn render_loop(gpu: &Gpu, layer: &CAMetalLayer, sink: &CaptureSink<Frame>, waker: &Waker, shared: &RenderShared) {
    let pass = MTLRenderPassDescriptor::renderPassDescriptor();
    // SAFETY: index 0 always exists.
    let att = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
    att.setLoadAction(MTLLoadAction::Clear);
    att.setStoreAction(MTLStoreAction::Store);
    att.setClearColor(MTLClearColor { red: 0.0, green: 0.0, blue: 0.0, alpha: 1.0 });

    // Fixed ring: the last 3 frames stay alive (at most 2 drawables + 1 being encoded).
    let mut ring: [Option<Held>; 3] = [None, None, None];
    let mut latest: Option<usize> = None;
    let mut presented: u32 = 0;

    while !shared.stop.load(Ordering::Acquire) {
        let stopwatch = shared.stopwatch.load(Ordering::Relaxed);
        // With the stopwatch on, keep it ticking even without video (frames still present
        // the instant they arrive; the timeout only fires when nothing came in).
        waker.wait_ns(if stopwatch { 20_000_000 } else { 250_000_000 });
        if shared.stop.load(Ordering::Acquire) {
            break;
        }
        autoreleasepool(|_| {
            let redraw = shared.redraw.swap(false, Ordering::AcqRel);
            if !sink.mailbox.has_frame() && !redraw && !stopwatch {
                return;
            }
            // Acquire the drawable FIRST (it can block until one is free), then take the newest
            // frame, so what we draw is never older than that wait.
            let Some(drawable) = layer.nextDrawable() else { return };
            let new = sink.mailbox.take();
            let is_new = new.is_some();
            if let Some(frame) = new {
                if let Some(h) = wrap_frame(gpu, frame) {
                    let slot = latest.map(|i| (i + 1) % 3).unwrap_or(0);
                    ring[slot] = Some(h);
                    latest = Some(slot);
                }
            }
            let upload_done_ns = clock::now_ns();
            let cur = latest.and_then(|i| ring[i].as_ref());

            if shared.shot_req.load(Ordering::Relaxed)
                && let Some(h) = cur
            {
                if let Ok(mut g) = shared.shot.lock() {
                    *g = Some(h.frame.share());
                }
                shared.shot_req.store(false, Ordering::Relaxed);
            }

            let target = drawable.texture();
            let (dw, dh) = (target.width() as f64, target.height() as f64);
            att.setTexture(Some(&target));
            let Some(cb) = gpu.queue.commandBuffer() else {
                att.setTexture(None);
                return;
            };
            let Some(enc) = cb.renderCommandEncoderWithDescriptor(&pass) else {
                att.setTexture(None);
                return;
            };
            if let Some(h) = cur {
                let scaling = shared.scaling.load(Ordering::Relaxed);
                let (x, y, w, hh) = place(scaling, h.w as f64, h.h as f64, dw, dh);
                let range = shared.range.load(Ordering::Relaxed);
                let full = match range {
                    1 => false,
                    2 => true,
                    // Auto: the format says full ('420f'), or the detector saw full-range luma.
                    _ => h.pixfmt == FOURCC_420F || sink.signal.try_lock().map(|d| d.full_range_detected()).unwrap_or(false),
                };
                let params = Params {
                    src_size: [h.w as f32, h.h as f32],
                    dst_size: [w as f32, hh as f32],
                    sharp_scale: ((w / h.w as f64).max(1.0)) as f32,
                    sharpen: shared.sharpen_milli.load(Ordering::Relaxed) as f32 / 1000.0,
                    // Integer mode downscaling (window smaller than the source): filter it.
                    mode: if scaling == 1 && w < h.w as f64 { 0 } else { scaling as u32 },
                    flags: (full as u32) | (((h.pixfmt == FOURCC_2VUY) as u32) << 1),
                };
                let pipe = match h.kind {
                    Kind::Packed => &gpu.p_packed,
                    Kind::PackedRg => &gpu.p_packed_rg,
                    Kind::Biplanar => &gpu.p_biplanar,
                    Kind::Rgb => &gpu.p_rgb,
                };
                enc.setRenderPipelineState(pipe);
                enc.setViewport(MTLViewport { originX: x, originY: y, width: w, height: hh, znear: 0.0, zfar: 1.0 });
                let t0 = CVMetalTextureGetTexture(&h.tex0);
                let t1 = h.tex1.as_ref().and_then(|t| CVMetalTextureGetTexture(t));
                // SAFETY: textures stay alive in `ring` until the GPU is done; params is copied.
                unsafe {
                    enc.setFragmentTexture_atIndex(t0.as_deref(), 0);
                    enc.setFragmentTexture_atIndex(t1.as_deref(), 1);
                    enc.setFragmentBytes_length_atIndex(NonNull::from(&params).cast::<c_void>(), std::mem::size_of::<Params>(), 0);
                    enc.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3);
                }
            }
            if stopwatch {
                let s = (dh / 1080.0).max(0.5);
                let ov = OverlayParams { size: [560.0, 160.0], ms: ((clock::now_ns() / 1_000_000) % 10_000_000) as u32, frame: presented };
                enc.setRenderPipelineState(&gpu.p_overlay);
                enc.setViewport(MTLViewport {
                    originX: (24.0 * s).round(),
                    originY: (24.0 * s).round(),
                    width: 560.0 * s,
                    height: 160.0 * s,
                    znear: 0.0,
                    zfar: 1.0,
                });
                // SAFETY: params copied by Metal.
                unsafe {
                    enc.setFragmentBytes_length_atIndex(NonNull::from(&ov).cast::<c_void>(), std::mem::size_of::<OverlayParams>(), 0);
                    enc.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3);
                }
            }
            enc.endEncoding();
            let d: &ProtocolObject<dyn MTLDrawable> = ProtocolObject::from_ref(&*drawable);
            cb.presentDrawable(d);
            cb.commit();
            att.setTexture(None);
            let present_ns = clock::now_ns();
            presented = presented.wrapping_add(1);
            shared.presented.fetch_add(1, Ordering::Relaxed);
            if let Some(h) = cur {
                shared.last_src.store(((h.w as u64) << 32) | h.h as u64, Ordering::Relaxed);
                if is_new {
                    sink.stats.on_present(PresentTiming {
                        arrival_ns: h.frame.arrival_ns,
                        upload_done_ns,
                        present_ns,
                        device_age_ns: h.frame.device_age_ns,
                    });
                }
            }
            if presented.is_multiple_of(600) {
                gpu.cache.flush(0);
            }
        });
    }
    // Release everything that references capture buffers before the thread exits.
    for r in ring.iter_mut() {
        *r = None;
    }
}
