//! AVFoundation capture.
//!
//! * Devices come from `AVCaptureDeviceDiscoverySession` (external UVC devices + the built-in
//!   camera for testing).
//! * Modes come from `device.formats` (one `VideoMode` per frame-rate range maximum, plus common
//!   rates inside continuous ranges). `native_index` is the index into `device.formats`.
//! * `open` uses `AVCaptureSessionPresetInputPriority` and sets `activeFormat` and the frame
//!   duration explicitly, so the session never picks a format behind our back.
//! * `AVCaptureVideoDataOutput` delivers the device-native pixel format (no conversion),
//!   `alwaysDiscardsLateVideoFrames = YES`, delegate on a serial user-interactive queue.
//! * The delegate retains the `CVPixelBuffer` (no copy), puts it into the single-slot mailbox
//!   and wakes the renderer. Every ~250 ms (about every 15th frame at 60 fps) it also takes a
//!   tiny luma probe for the signal detector, after the frame has been published.
use crate::core::clock;
use crate::core::modes::{DeviceInfo, PixelFormat, VideoMode};
use crate::core::signal::{FrameProbe, probe_luma_plane, probe_packed422};
use crate::platform::{CaptureBackend, CaptureSink};
use block2::RcBlock;
use dispatch2::{DispatchQoS, DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, available, define_class, msg_send, sel};
use objc2_av_foundation::{
    AVAuthorizationStatus, AVCaptureConnection, AVCaptureDevice, AVCaptureDeviceDiscoverySession, AVCaptureDeviceFormat, AVCaptureDeviceInput,
    AVCaptureDevicePosition, AVCaptureDeviceType, AVCaptureDeviceTypeBuiltInWideAngleCamera, AVCaptureOutput, AVCaptureSession,
    AVCaptureVideoDataOutput, AVCaptureVideoDataOutputSampleBufferDelegate, AVMediaTypeAudio, AVMediaTypeVideo,
};
use objc2_core_foundation::{CFRetained, CFString};
use objc2_core_media::{CMClock, CMFormatDescription, CMSampleBuffer, CMTime, CMTimeFlags, CMVideoFormatDescriptionGetDimensions};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRow, CVPixelBufferGetBytesPerRowOfPlane,
    CVPixelBufferGetHeight, CVPixelBufferGetHeightOfPlane, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth, CVPixelBufferGetWidthOfPlane,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelBufferPixelFormatTypeKey,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSObject, NSString};
use std::cell::Cell;
use std::ffi::{CStr, c_char, c_void};
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::Ordering;

// FourCC codes (CoreVideo pixel formats / CoreMedia codec types).
pub const FOURCC_YUVS: u32 = 0x7975_7673; // 'yuvs' = YUY2 (Y0 Cb Y1 Cr)
pub const FOURCC_2VUY: u32 = 0x3276_7579; // '2vuy' = UYVY (Cb Y0 Cr Y1)
pub const FOURCC_420V: u32 = 0x3432_3076; // '420v' = NV12 video range
pub const FOURCC_420F: u32 = 0x3432_3066; // '420f' = NV12 full range
pub const FOURCC_BGRA: u32 = 0x4247_5241; // 'BGRA'
pub const FOURCC_ARGB: u32 = 0x0000_0020; // kCVPixelFormatType_32ARGB
const FOURCC_DMB1: u32 = 0x646d_6231; // 'dmb1' (MJPEG, OpenDML)
const FOURCC_JPEG: u32 = 0x6a70_6567; // 'jpeg'
const FOURCC_MJPA: u32 = 0x6d6a_7061; // 'mjpa'

/// Probe at most this often (about every 15th frame at 60 fps; independent of the frame
/// rate so a 10 fps watch mode still refreshes the stall detector often enough).
const PROBE_INTERVAL_NS: u64 = 250_000_000;

pub fn fourcc_str(c: u32) -> String {
    let b = c.to_be_bytes();
    if b.iter().all(|x| x.is_ascii_graphic() || *x == b' ') { b.iter().map(|&x| x as char).collect() } else { format!("0x{c:08x}") }
}

pub fn fourcc_to_format(c: u32) -> PixelFormat {
    match c {
        FOURCC_YUVS => PixelFormat::Yuy2,
        FOURCC_2VUY => PixelFormat::Uyvy,
        FOURCC_420V | FOURCC_420F => PixelFormat::Nv12,
        FOURCC_DMB1 | FOURCC_JPEG | FOURCC_MJPA => PixelFormat::Mjpeg,
        FOURCC_BGRA | FOURCC_ARGB => PixelFormat::Rgb32,
        _ => PixelFormat::Other,
    }
}

/// A captured frame: the retained device buffer (no copy) plus timing.
pub struct Frame {
    pub pixbuf: CFRetained<CVPixelBuffer>,
    /// `core::clock::now_ns()` when the delegate received the buffer.
    pub arrival_ns: u64,
    /// Sample presentation timestamp -> arrival, on the session's clock.
    pub device_age_ns: Option<u64>,
}
// SAFETY: CVPixelBuffer is a thread-safe, reference-counted CF object; the frame is only read
// after publication through the mailbox.
unsafe impl Send for Frame {}

impl Frame {
    /// Another handle to the same buffer (CFRetain, no copy, no allocation).
    pub fn share(&self) -> Frame {
        Frame { pixbuf: self.pixbuf.clone(), arrival_ns: self.arrival_ns, device_age_ns: self.device_age_ns }
    }
}

// ---------------------------------------------------------------------------------------------
// Permissions

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permission {
    Authorized,
    NotDetermined,
    Denied,
}

fn media_type(video: bool) -> Option<&'static NSString> {
    // SAFETY: framework constants, valid for the program lifetime.
    unsafe { if video { AVMediaTypeVideo } else { AVMediaTypeAudio } }
}

/// Camera (`video = true`) or microphone permission status (TCC).
pub fn permission(video: bool) -> Permission {
    let Some(mt) = media_type(video) else { return Permission::Denied };
    // SAFETY: valid media type constant.
    let st = unsafe { AVCaptureDevice::authorizationStatusForMediaType(mt) };
    if st == AVAuthorizationStatus::Authorized {
        Permission::Authorized
    } else if st == AVAuthorizationStatus::NotDetermined {
        Permission::NotDetermined
    } else {
        Permission::Denied
    }
}

/// Ask for permission (shows the system prompt once). `done` runs on an arbitrary queue.
pub fn request_permission(video: bool, done: impl Fn(bool) + Send + 'static) {
    let Some(mt) = media_type(video) else {
        done(false);
        return;
    };
    let block = RcBlock::new(move |granted: Bool| done(granted.as_bool()));
    // SAFETY: valid media type, the block is copied by AVFoundation.
    unsafe { AVCaptureDevice::requestAccessForMediaType_completionHandler(mt, &block) };
}

// ---------------------------------------------------------------------------------------------
// Devices and modes

unsafe extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}
const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;

/// Look up an exported `NSString *const` at runtime, so newer constants (e.g.
/// `AVCaptureDeviceTypeExternal`, macOS 14) do not make the binary fail to load on older systems.
pub(crate) fn ns_const(name: &CStr) -> Option<&'static NSString> {
    // SAFETY: dlsym with RTLD_DEFAULT; the symbol, if present, is a `NSString *const`.
    unsafe {
        let p = dlsym(RTLD_DEFAULT, name.as_ptr()) as *const *const NSString;
        if p.is_null() || (*p).is_null() { None } else { Some(&**p) }
    }
}

fn av_devices() -> Vec<Retained<AVCaptureDevice>> {
    let mut types: Vec<&AVCaptureDeviceType> = Vec::new();
    if available!(macos = 14.0) {
        if let Some(t) = ns_const(c"AVCaptureDeviceTypeExternal") {
            types.push(t);
        }
    } else if let Some(t) = ns_const(c"AVCaptureDeviceTypeExternalUnknown") {
        types.push(t);
    }
    // SAFETY: framework constant (macOS 10.15+).
    types.push(unsafe { AVCaptureDeviceTypeBuiltInWideAngleCamera });
    let arr = NSArray::from_slice(&types);
    // SAFETY: valid arguments; the discovery session only lists devices.
    let ds = unsafe {
        AVCaptureDeviceDiscoverySession::discoverySessionWithDeviceTypes_mediaType_position(
            &arr,
            media_type(true),
            AVCaptureDevicePosition::Unspecified,
        )
    };
    // SAFETY: plain getter.
    unsafe { ds.devices() }.to_vec()
}

fn device_info(d: &AVCaptureDevice) -> DeviceInfo {
    // SAFETY: plain getters.
    unsafe { DeviceInfo { name: d.localizedName().to_string(), id: d.uniqueID().to_string() } }
}

fn find_av_device(info: &DeviceInfo) -> Option<Retained<AVCaptureDevice>> {
    if !info.id.is_empty() {
        // SAFETY: plain class method.
        if let Some(d) = unsafe { AVCaptureDevice::deviceWithUniqueID(&NSString::from_str(&info.id)) } {
            return Some(d);
        }
    }
    av_devices().into_iter().find(|d| device_info(d).name == info.name)
}

fn format_dims_subtype(f: &AVCaptureDeviceFormat) -> (u32, u32, u32) {
    // SAFETY: plain getters on a valid format description.
    unsafe {
        let desc: Retained<CMFormatDescription> = f.formatDescription();
        let dims = CMVideoFormatDescriptionGetDimensions(&desc);
        (dims.width.max(0) as u32, dims.height.max(0) as u32, desc.media_sub_type())
    }
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a.max(1)
}

/// Frame rate as a reduced fraction that fits in u32 (from a frame *duration*).
fn duration_to_rate(d: CMTime) -> Option<(u32, u32)> {
    if d.value <= 0 || d.timescale <= 0 {
        return None;
    }
    let (mut num, mut den) = (d.timescale as u64, d.value as u64);
    let g = gcd(num, den);
    num /= g;
    den /= g;
    while num > u32::MAX as u64 || den > u32::MAX as u64 {
        num /= 10;
        den /= 10;
    }
    if num == 0 || den == 0 { None } else { Some((num as u32, den as u32)) }
}

fn format_modes(index: u32, f: &AVCaptureDeviceFormat) -> Vec<VideoMode> {
    let (w, h, sub) = format_dims_subtype(f);
    let format = fourcc_to_format(sub);
    let mut out = Vec::new();
    // SAFETY: plain getters.
    let ranges = unsafe { f.videoSupportedFrameRateRanges() };
    for r in ranges.iter() {
        // SAFETY: plain getters.
        let (min, max, min_dur) = unsafe { (r.minFrameRate(), r.maxFrameRate(), r.minFrameDuration()) };
        let (num, den) = duration_to_rate(min_dur).unwrap_or(((max.round() as u32).max(1), 1));
        out.push(VideoMode { width: w, height: h, fps_num: num, fps_den: den, format, native_index: index });
        for common in [60u32, 50, 30, 25, 24] {
            let c = common as f64;
            if c < max - 0.5 && c >= min - 0.01 {
                out.push(VideoMode { width: w, height: h, fps_num: common, fps_den: 1, format, native_index: index });
            }
        }
    }
    out
}

/// The frame duration to request for `fps` on format `f` (exact values from the ranges, so
/// AVFoundation never throws for an unsupported duration).
fn pick_duration(f: &AVCaptureDeviceFormat, mode: &VideoMode) -> Option<CMTime> {
    let fps = mode.fps();
    // SAFETY: plain getters.
    let ranges = unsafe { f.videoSupportedFrameRateRanges() };
    for r in ranges.iter() {
        // SAFETY: plain getters.
        if (unsafe { r.maxFrameRate() } - fps).abs() < 0.05 {
            return Some(unsafe { r.minFrameDuration() });
        }
    }
    for r in ranges.iter() {
        // SAFETY: plain getters.
        let (min, max) = unsafe { (r.minFrameRate(), r.maxFrameRate()) };
        if fps >= min - 0.01 && fps <= max + 0.01 {
            // SAFETY: CMTimeMake.
            return Some(unsafe { CMTime::new(mode.fps_den as i64, mode.fps_num as i32) });
        }
    }
    None
}

// ---------------------------------------------------------------------------------------------
// Signal probe

/// Tiny luma probe of a pixel buffer (read-only lock, ~600 byte reads).
pub(crate) fn probe_pixel_buffer(pb: &CVPixelBuffer) -> Option<FrameProbe> {
    // SAFETY: lock/unlock are balanced; reads stay inside `stride * height` of each plane.
    unsafe {
        if CVPixelBufferLockBaseAddress(pb, CVPixelBufferLockFlags::ReadOnly) != 0 {
            return None;
        }
        let fmt = CVPixelBufferGetPixelFormatType(pb);
        let res = match fmt {
            FOURCC_YUVS | FOURCC_2VUY | FOURCC_BGRA | FOURCC_ARGB => {
                let base = CVPixelBufferGetBaseAddress(pb) as *const u8;
                let stride = CVPixelBufferGetBytesPerRow(pb);
                let (w, h) = (CVPixelBufferGetWidth(pb), CVPixelBufferGetHeight(pb));
                if base.is_null() {
                    None
                } else {
                    let data = std::slice::from_raw_parts(base, stride * h);
                    Some(match fmt {
                        FOURCC_YUVS => probe_packed422(data, stride, w, h, 0),
                        FOURCC_2VUY => probe_packed422(data, stride, w, h, 1),
                        // 4 bytes per pixel: treat as 2 "pairs" per pixel and read G (BGRA: offset 1, ARGB: offset 2 -> 1 is close enough).
                        _ => probe_packed422(data, stride, w * 2, h, 1),
                    })
                }
            }
            FOURCC_420V | FOURCC_420F => {
                let base = CVPixelBufferGetBaseAddressOfPlane(pb, 0) as *const u8;
                let stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
                let (w, h) = (CVPixelBufferGetWidthOfPlane(pb, 0), CVPixelBufferGetHeightOfPlane(pb, 0));
                if base.is_null() { None } else { Some(probe_luma_plane(std::slice::from_raw_parts(base, stride * h), stride, w, h)) }
            }
            _ => None,
        };
        CVPixelBufferUnlockBaseAddress(pb, CVPixelBufferLockFlags::ReadOnly);
        res
    }
}

// ---------------------------------------------------------------------------------------------
// Delegate

fn cmtime_ns(t: CMTime) -> Option<i128> {
    if t.flags.contains(CMTimeFlags::Valid) && t.timescale > 0 { Some(t.value as i128 * 1_000_000_000 / t.timescale as i128) } else { None }
}

pub(crate) struct DelegateIvars {
    sink: Arc<CaptureSink<Frame>>,
    /// The session's synchronization clock (sample timestamps are on this clock).
    clock: CFRetained<CMClock>,
    last_probe_ns: Cell<u64>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop impl.
    #[unsafe(super(NSObject))]
    #[name = "ZeroCaptureDelegate"]
    #[ivars = DelegateIvars]
    pub(crate) struct CaptureDelegate;

    unsafe impl NSObjectProtocol for CaptureDelegate {}

    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for CaptureDelegate {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn did_output(&self, _output: &AVCaptureOutput, sample: &CMSampleBuffer, _conn: &AVCaptureConnection) {
            self.on_sample(sample);
        }
    }
);

impl CaptureDelegate {
    fn new(sink: Arc<CaptureSink<Frame>>, clock: CFRetained<CMClock>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(DelegateIvars { sink, clock, last_probe_ns: Cell::new(0) });
        // SAFETY: NSObject init.
        unsafe { msg_send![super(this), init] }
    }

    /// Per-frame hot path: no logging, no locks (the probe uses try_lock ~4x/s), one Box.
    #[inline]
    fn on_sample(&self, sample: &CMSampleBuffer) {
        let iv = self.ivars();
        let sink = &iv.sink;
        if sink.is_stopped() {
            return;
        }
        let now = clock::now_ns();
        // SAFETY: valid sample buffer for the duration of the callback; the image buffer is retained.
        let Some(pb) = (unsafe { sample.image_buffer() }) else { return };
        // SAFETY: plain getters (CMClockGetTime is mach_absolute_time based, no allocation).
        let device_age_ns = unsafe {
            match (cmtime_ns(iv.clock.time()), cmtime_ns(sample.presentation_time_stamp())) {
                (Some(c), Some(p)) if c >= p && c - p < 1_000_000_000 => Some((c - p) as u64),
                _ => None,
            }
        };
        let probe = now.saturating_sub(iv.last_probe_ns.get()) >= PROBE_INTERVAL_NS;
        let keep = if probe { Some(pb.clone()) } else { None };
        let replaced = sink.mailbox.put(Frame { pixbuf: pb, arrival_ns: now, device_age_ns });
        sink.stats.on_arrival(now, replaced);
        (sink.wake)();
        if let Some(pb) = keep {
            iv.last_probe_ns.set(now);
            if let Ok(mut s) = sink.signal.try_lock() {
                match probe_pixel_buffer(&pb) {
                    Some(p) => s.on_probe(now, p),
                    // A format the probe cannot read must still count as "frames flowing".
                    None => s.on_frame(now),
                }
            }
        } else if let Ok(mut s) = sink.signal.try_lock() {
            s.on_frame(now);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Capture backend

pub struct Capture {
    session: Retained<AVCaptureSession>,
    device: Retained<AVCaptureDevice>,
    input: Retained<AVCaptureDeviceInput>,
    output: Retained<AVCaptureVideoDataOutput>,
    _delegate: Retained<CaptureDelegate>,
    queue: DispatchRetained<DispatchQueue>,
    sink: Arc<CaptureSink<Frame>>,
    /// Pixel format the output actually delivers.
    pub delivered: u32,
    running: bool,
}
// SAFETY: AVCaptureSession and friends are thread-safe for the calls made here (start/stop/
// getters); the struct is only moved between threads, never shared.
unsafe impl Send for Capture {}

impl Capture {
    /// False once the device was unplugged or the session stopped on its own (runtime error).
    pub fn is_healthy(&self) -> bool {
        // SAFETY: plain getters.
        unsafe { self.running && self.device.isConnected() && self.session.isRunning() }
    }

    /// The device is held by another application (best effort, external devices only).
    pub fn in_use_elsewhere(&self) -> bool {
        // SAFETY: plain getter.
        unsafe { self.device.isInUseByAnotherApplication() }
    }
}

fn pixel_format_settings(fmt: u32) -> Retained<NSDictionary<NSString, AnyObject>> {
    // SAFETY: CFString and NSString are toll-free bridged.
    let key: &NSString = unsafe { &*(kCVPixelBufferPixelFormatTypeKey as *const CFString as *const NSString) };
    let num = NSNumber::new_u32(fmt);
    let obj: &AnyObject = num.as_ref();
    NSDictionary::from_slices(&[key], &[obj])
}

/// Which pixel format to ask the output for: the native one when it is uncompressed (no
/// conversion at all), otherwise a decoded packed 4:2:2 / NV12 format.
fn choose_output_format(native: u32, available: &[u32]) -> Option<u32> {
    let uncompressed = matches!(native, FOURCC_YUVS | FOURCC_2VUY | FOURCC_420V | FOURCC_420F | FOURCC_BGRA);
    if uncompressed && (available.is_empty() || available.contains(&native)) {
        return Some(native);
    }
    [FOURCC_2VUY, FOURCC_YUVS, FOURCC_420V, FOURCC_BGRA].into_iter().find(|f| available.contains(f))
}

impl CaptureBackend for Capture {
    type Frame = Frame;

    fn list_devices() -> Vec<DeviceInfo> {
        av_devices().iter().map(|d| device_info(d)).collect()
    }

    fn list_modes(device: &DeviceInfo) -> Result<Vec<VideoMode>, String> {
        let d = find_av_device(device).ok_or_else(|| format!("device {:?} not found", device.name))?;
        // SAFETY: plain getter.
        let formats = unsafe { d.formats() };
        let mut out = Vec::new();
        for (i, f) in formats.iter().enumerate() {
            out.extend(format_modes(i as u32, &f));
        }
        Ok(out)
    }

    fn open(device: &DeviceInfo, mode: &VideoMode, sink: Arc<CaptureSink<Frame>>) -> Result<Self, String> {
        let dev = find_av_device(device).ok_or_else(|| format!("device {:?} not found", device.name))?;
        // SAFETY: plain getters.
        let formats = unsafe { dev.formats() };
        let matches = |f: &AVCaptureDeviceFormat| {
            let (w, h, sub) = format_dims_subtype(f);
            w == mode.width && h == mode.height && fourcc_to_format(sub) == mode.format
        };
        let fmt = formats
            .iter()
            .nth(mode.native_index as usize)
            .filter(|f| matches(f))
            .or_else(|| formats.iter().find(|f| matches(f) && pick_duration(f, mode).is_some()))
            .ok_or_else(|| format!("mode {} not offered by {}", mode.key(), device.name))?;
        let native = format_dims_subtype(&fmt).2;
        let duration = pick_duration(&fmt, mode);

        // SAFETY: standard AVFoundation session setup. Every call that can throw is guarded
        // (canAdd*/canSetSessionPreset, format taken from `formats`, durations from its ranges,
        // pixel format checked against availableVideoCVPixelFormatTypes).
        unsafe {
            let input = AVCaptureDeviceInput::deviceInputWithDevice_error(&dev)
                .map_err(|e| format!("cannot open {}: {}", device.name, e.localizedDescription()))?;
            let session = AVCaptureSession::new();
            session.beginConfiguration();
            // Looked up at runtime so an older macOS without the symbol still loads the binary.
            if let Some(preset) = ns_const(c"AVCaptureSessionPresetInputPriority")
                && session.canSetSessionPreset(preset)
            {
                session.setSessionPreset(preset);
            }
            if !session.canAddInput(&input) {
                session.commitConfiguration();
                return Err(format!("{} is busy (in use by another app?)", device.name));
            }
            session.addInput(&input);

            let output = AVCaptureVideoDataOutput::new();
            output.setAlwaysDiscardsLateVideoFrames(true);
            if !session.canAddOutput(&output) {
                session.commitConfiguration();
                return Err("cannot add video output".into());
            }
            session.addOutput(&output);
            let available: Vec<u32> = output.availableVideoCVPixelFormatTypes().iter().map(|n| n.unsignedIntValue()).collect();
            let delivered = match choose_output_format(native, &available) {
                Some(f) => {
                    output.setVideoSettings(Some(&pixel_format_settings(f)));
                    f
                }
                // Nothing we know is offered: keep the output's default settings.
                None => native,
            };

            let clock: CFRetained<CMClock> = {
                #[allow(deprecated)] // masterClock: fallback for macOS < 12.3
                let sc = if session.respondsToSelector(sel!(synchronizationClock)) { session.synchronizationClock() } else { session.masterClock() };
                match sc {
                    Some(c) => CFRetained::retain(NonNull::from(&*c)),
                    None => CMClock::host_time_clock(),
                }
            };
            let attr = DispatchQueueAttr::with_qos_class(DispatchQueueAttr::SERIAL, DispatchQoS::UserInteractive, 0);
            let queue = DispatchQueue::new("app.zero.capture", Some(&attr));
            let delegate = CaptureDelegate::new(sink.clone(), clock);
            output.setSampleBufferDelegate_queue(Some(ProtocolObject::from_ref(&*delegate)), Some(&queue));

            match dev.lockForConfiguration() {
                Ok(()) => {
                    dev.setActiveFormat(&fmt);
                    if let Some(d) = duration {
                        dev.setActiveVideoMinFrameDuration(d);
                        dev.setActiveVideoMaxFrameDuration(d);
                    }
                    dev.unlockForConfiguration();
                }
                Err(e) => {
                    session.commitConfiguration();
                    return Err(format!("cannot configure {}: {}", device.name, e.localizedDescription()));
                }
            }
            session.commitConfiguration();

            sink.stopped.store(false, Ordering::Release);
            session.startRunning();
            if !session.isRunning() {
                output.setSampleBufferDelegate_queue(None, None);
                return Err(format!("{} did not start streaming", device.name));
            }
            // Some devices reset the format when the session starts: re-apply once if needed.
            if !std::ptr::eq(&*dev.activeFormat(), &*fmt) && dev.lockForConfiguration().is_ok() {
                dev.setActiveFormat(&fmt);
                if let Some(d) = duration {
                    dev.setActiveVideoMinFrameDuration(d);
                    dev.setActiveVideoMaxFrameDuration(d);
                }
                dev.unlockForConfiguration();
            }
            crate::zlog!("capture: {} {} (native {} -> delivered {})", device.name, mode.label(), fourcc_str(native), fourcc_str(delivered));
            Ok(Capture { session, device: dev, input, output, _delegate: delegate, queue, sink, delivered, running: true })
        }
    }

    fn stop(&mut self) {
        if !self.running {
            return;
        }
        self.running = false;
        self.sink.stopped.store(true, Ordering::Release);
        // SAFETY: detach the delegate, stop, then flush the callback queue so no callback runs
        // after stop() returns.
        unsafe {
            self.output.setSampleBufferDelegate_queue(None, None);
            self.session.stopRunning();
            self.queue.exec_sync(|| {});
            self.session.beginConfiguration();
            self.session.removeOutput(&self.output);
            self.session.removeInput(&self.input);
            self.session.commitConfiguration();
        }
        self.sink.mailbox.clear();
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop();
    }
}
