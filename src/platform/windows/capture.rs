//! Media Foundation capture. OWNER: Windows video agent.
//!
//! Source Reader in ASYNC callback mode with exactly one `ReadSample` in flight, low-latency
//! mode, no converters / video processing / camera plugins for uncompressed formats and no
//! D3D manager (the renderer does one copy into its own texture). MJPEG modes are a fallback:
//! converters are enabled so the reader can insert its (software) MJPEG decoder, output YUY2
//! (or NV12).
//!
//! Per frame the callback does: arrival timestamp, device age, a cheap signal update (a probe
//! of ~600 bytes every ~quarter second, otherwise a single store under `try_lock`), one
//! `Mailbox::put` (the only allocation), stats, wake, next `ReadSample`. Nothing blocks.
//!
//! Device age ("OS capture stack time"): `MFSampleExtension_DeviceReferenceSystemTime` is the
//! QPC time (100 ns) at which the driver/frame server stamped the frame. If a sample does not
//! carry it, the sample time is used *only* if it is plausibly QPC based (within 1 s before
//! now); otherwise no age is reported. `Capture::timestamp_source` tells which one was used.
use super::util;
use crate::core::clock;
use crate::core::modes::{DeviceInfo, PixelFormat, VideoMode};
use crate::core::signal::{FrameProbe, probe_luma_plane, probe_packed422};
use crate::platform::{CaptureBackend, CaptureEvent, CaptureSink};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::{E_ACCESSDENIED, E_FAIL};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Threading::THREAD_PRIORITY_HIGHEST;
use windows::core::*;

const FIRST_VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;

pub const IN_USE_MSG: &str = "The capture card is in use by another app (OBS, Camera, Discord, a browser...). Close it and Zero reconnects automatically.";

/// Negotiated output format of the capture stream (what the frames really contain).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameInfo {
    pub format: PixelFormat,
    pub width: u32,
    /// Visible height (minimum display aperture if the type has one).
    pub height: u32,
    /// Allocated rows of the luma plane (>= height; NV12 chroma starts at `pitch * alloc_height`).
    pub alloc_height: u32,
    /// MF_MT_DEFAULT_STRIDE in bytes (0 = unknown). Only used for non-2D buffers.
    pub stride: u32,
}

/// Which clock `Frame::device_age_ns` was derived from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TimestampSource {
    Unknown = 0,
    /// MFSampleExtension_DeviceReferenceSystemTime (QPC, 100 ns).
    DeviceReference = 1,
    /// IMFSample::GetSampleTime, verified to be on the QPC time base.
    SampleTime = 2,
    /// Neither is usable.
    None = 3,
}

impl TimestampSource {
    pub fn name(self) -> &'static str {
        match self {
            TimestampSource::Unknown => "unknown",
            TimestampSource::DeviceReference => "MFSampleExtension_DeviceReferenceSystemTime (QPC)",
            TimestampSource::SampleTime => "sample time (QPC based)",
            TimestampSource::None => "none (no QPC timestamp on samples)",
        }
    }
}

/// A captured frame. Keeps the IMFSample (and its buffer) alive until dropped.
pub struct Frame {
    pub sample: IMFSample,
    pub arrival_ns: u64,
    pub device_age_ns: Option<u64>,
    pub info: FrameInfo,
    /// 1-based sequence number within the capture session (gaps = frames replaced in the mailbox).
    pub seq: u64,
}
unsafe impl Send for Frame {}

impl Frame {
    /// Lock the frame's buffer for reading (zero-copy for 2D buffers).
    pub fn lock(&self) -> Result<FrameLock> {
        unsafe { lock_sample(&self.sample, &self.info) }
    }

    /// A frame backed by a plain memory buffer (tightly packed rows). Used by tests to drive
    /// the renderer without a capture device.
    pub fn synthetic(info: FrameInfo, data: &[u8]) -> Result<Frame> {
        ensure_mf()?;
        unsafe {
            let buf = MFCreateMemoryBuffer(data.len() as u32)?;
            let mut p = std::ptr::null_mut();
            buf.Lock(&mut p, None, None)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
            buf.Unlock()?;
            buf.SetCurrentLength(data.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            Ok(Frame { sample, arrival_ns: clock::now_ns(), device_age_ns: None, info, seq: 1 })
        }
    }
}

/// A locked sample buffer. Unlocks on drop.
pub struct FrameLock {
    b2: Option<IMF2DBuffer>,
    buf: IMFMediaBuffer,
    pub data: *const u8,
    /// Bytes per row of the (first) plane.
    pub pitch: usize,
    /// Readable bytes starting at `data`.
    pub len: usize,
    info: FrameInfo,
}

impl FrameLock {
    pub fn bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.data, self.len) }
    }
    /// Packed 4:2:2 or the NV12 luma plane: `height` rows of `pitch` bytes.
    pub fn plane0(&self) -> &[u8] {
        let n = (self.pitch * self.info.height as usize).min(self.len);
        &self.bytes()[..n]
    }
    /// NV12 interleaved chroma plane (height/2 rows of `pitch` bytes), if present.
    pub fn plane1(&self) -> Option<&[u8]> {
        let off = self.pitch * self.info.alloc_height.max(self.info.height) as usize;
        let n = self.pitch * (self.info.height as usize).div_ceil(2);
        if off + n <= self.len { Some(&self.bytes()[off..off + n]) } else { None }
    }
}

impl Drop for FrameLock {
    fn drop(&mut self) {
        unsafe {
            match &self.b2 {
                Some(b) => {
                    let _ = b.Unlock2D();
                }
                None => {
                    let _ = self.buf.Unlock();
                }
            }
        }
    }
}

fn plane_rows(info: &FrameInfo) -> usize {
    match info.format {
        PixelFormat::Nv12 => info.alloc_height as usize + (info.height as usize).div_ceil(2),
        _ => info.height as usize,
    }
}

fn default_pitch(info: &FrameInfo) -> usize {
    if info.stride > 0 {
        return info.stride as usize;
    }
    match info.format {
        PixelFormat::Yuy2 | PixelFormat::Uyvy => info.width as usize * 2,
        PixelFormat::Rgb32 => info.width as usize * 4,
        _ => info.width as usize,
    }
}

unsafe fn lock_sample(sample: &IMFSample, info: &FrameInfo) -> Result<FrameLock> {
    unsafe {
        let buf = sample.GetBufferByIndex(0)?;
        if let Ok(b2) = buf.cast::<IMF2DBuffer2>() {
            let (mut scan, mut pitch, mut start, mut len) = (std::ptr::null_mut(), 0i32, std::ptr::null_mut(), 0u32);
            if b2.Lock2DSize(MF2DBuffer_LockFlags_Read, &mut scan, &mut pitch, &mut start, &mut len).is_ok() {
                if pitch > 0 && !scan.is_null() {
                    let avail = (len as usize).saturating_sub(scan as usize - start as usize);
                    return Ok(FrameLock { b2: Some(b2.cast()?), buf, data: scan, pitch: pitch as usize, len: avail, info: *info });
                }
                let _ = b2.Unlock2D();
            }
        }
        if let Ok(b2) = buf.cast::<IMF2DBuffer>() {
            let (mut scan, mut pitch) = (std::ptr::null_mut(), 0i32);
            if b2.Lock2D(&mut scan, &mut pitch).is_ok() {
                if pitch > 0 && !scan.is_null() {
                    let len = pitch as usize * plane_rows(info);
                    return Ok(FrameLock { b2: Some(b2), buf, data: scan, pitch: pitch as usize, len, info: *info });
                }
                let _ = b2.Unlock2D();
            }
        }
        let (mut p, mut max, mut cur) = (std::ptr::null_mut(), 0u32, 0u32);
        buf.Lock(&mut p, Some(&mut max), Some(&mut cur))?;
        Ok(FrameLock { b2: None, buf, data: p, pitch: default_pitch(info), len: cur as usize, info: *info })
    }
}

/// Cheap luma probe of a frame for the signal detector.
pub fn probe_frame(lock: &FrameLock, info: &FrameInfo) -> Option<FrameProbe> {
    let (w, h) = (info.width as usize, info.height as usize);
    match info.format {
        PixelFormat::Yuy2 => Some(probe_packed422(lock.plane0(), lock.pitch, w, h, 0)),
        PixelFormat::Uyvy => Some(probe_packed422(lock.plane0(), lock.pitch, w, h, 1)),
        PixelFormat::Nv12 => Some(probe_luma_plane(lock.plane0(), lock.pitch, w, h)),
        _ => None,
    }
}

pub(crate) fn subtype_to_format(g: &GUID) -> PixelFormat {
    if *g == MFVideoFormat_YUY2 {
        PixelFormat::Yuy2
    } else if *g == MFVideoFormat_NV12 {
        PixelFormat::Nv12
    } else if *g == MFVideoFormat_UYVY {
        PixelFormat::Uyvy
    } else if *g == MFVideoFormat_MJPG {
        PixelFormat::Mjpeg
    } else if *g == MFVideoFormat_RGB32 || *g == MFVideoFormat_ARGB32 {
        PixelFormat::Rgb32
    } else {
        PixelFormat::Other
    }
}

fn ensure_mf() -> Result<()> {
    use std::sync::OnceLock;
    static MF: OnceLock<bool> = OnceLock::new();
    let ok = *MF.get_or_init(|| unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL).is_ok() });
    if ok { Ok(()) } else { Err(Error::from(E_FAIL)) }
}

pub(crate) fn enum_activates() -> Result<Vec<IMFActivate>> {
    ensure_mf()?;
    unsafe {
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.unwrap();
        attrs.SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID)?;
        let mut pp: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFEnumDeviceSources(&attrs, &mut pp, &mut count)?;
        let mut out = Vec::new();
        if !pp.is_null() {
            for i in 0..count as usize {
                if let Some(a) = std::ptr::read(pp.add(i)) {
                    out.push(a);
                }
            }
            windows::Win32::System::Com::CoTaskMemFree(Some(pp as *const _));
        }
        Ok(out)
    }
}

pub(crate) fn activate_string(a: &IMFActivate, key: &GUID) -> String {
    unsafe {
        let mut p = PWSTR::null();
        let mut len = 0u32;
        if a.GetAllocatedString(key, &mut p, &mut len).is_ok() {
            let s = p.to_string().unwrap_or_default();
            windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
            s
        } else {
            String::new()
        }
    }
}

pub(crate) fn find_activate(dev: &DeviceInfo) -> Result<IMFActivate> {
    let list = enum_activates()?;
    let by_id = list.iter().find(|a| activate_string(a, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK).eq_ignore_ascii_case(&dev.id));
    let by_name = || list.iter().find(|a| activate_string(a, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME) == dev.name);
    by_id.or_else(by_name).cloned().ok_or_else(|| Error::from(E_FAIL))
}

fn mode_from_type(mt: &IMFMediaType, index: u32) -> VideoMode {
    unsafe {
        let sub = mt.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
        let fs = mt.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
        let fr = mt.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0);
        VideoMode {
            width: (fs >> 32) as u32,
            height: fs as u32,
            fps_num: (fr >> 32) as u32,
            fps_den: (fr as u32).max(1),
            format: subtype_to_format(&sub),
            native_index: index,
        }
    }
}

pub(crate) fn read_native_modes(reader: &IMFSourceReader) -> Vec<VideoMode> {
    let mut out = Vec::new();
    let mut i = 0u32;
    unsafe {
        while let Ok(mt) = reader.GetNativeMediaType(FIRST_VIDEO, i) {
            out.push(mode_from_type(&mt, i));
            i += 1;
        }
    }
    out
}

fn info_from_type(mt: &IMFMediaType) -> FrameInfo {
    unsafe {
        let sub = mt.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
        let fs = mt.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
        let (w, h) = ((fs >> 32) as u32, fs as u32);
        let stride = mt.GetUINT32(&MF_MT_DEFAULT_STRIDE).map(|s| (s as i32).unsigned_abs()).unwrap_or(0);
        // MFVideoArea { OffsetX: MFOffset(4), OffsetY: MFOffset(4), Area: SIZE(8) }
        let mut blob = [0u8; 16];
        let mut got = 0u32;
        let mut vis_h = h;
        if mt.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut blob, Some(&mut got)).is_ok() && got >= 16 {
            let cy = i32::from_le_bytes([blob[12], blob[13], blob[14], blob[15]]);
            if cy > 0 && (cy as u32) <= h {
                vis_h = cy as u32;
            }
        }
        FrameInfo { format: subtype_to_format(&sub), width: w, height: vis_h, alloc_height: h, stride }
    }
}

/// Map an MF/Win32 failure to a message a user can act on.
pub fn describe_hr(hr: HRESULT) -> String {
    const SHARING_VIOLATION: HRESULT = HRESULT(0x8007_0020_u32 as i32);
    const DEVICE_IN_USE: HRESULT = HRESULT(0x8007_00AA_u32 as i32); // ERROR_BUSY
    match hr {
        h if h == MF_E_VIDEO_DEVICE_LOCKED || h == MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED || h == SHARING_VIOLATION || h == DEVICE_IN_USE => IN_USE_MSG.into(),
        h if h == MF_E_HW_MFT_FAILED_START_STREAMING => {
            "The capture card could not start streaming (in use by another app, or not enough USB bandwidth).".into()
        }
        h if h == E_ACCESSDENIED => "Windows blocked camera access: Settings > Privacy & security > Camera > let desktop apps access your camera.".into(),
        h if h == MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED || h == MF_E_SHUTDOWN => "Capture card disconnected.".into(),
        h => format!("Capture error: {}", util::hr_text(&Error::from(h))),
    }
}

struct SendReader(IMFSourceReader);
unsafe impl Send for SendReader {}
unsafe impl Sync for SendReader {}

struct CbState {
    info: FrameInfo,
    seq: u64,
    probe_every: u64,
}

struct Shared {
    sink: Arc<CaptureSink<Frame>>,
    reader: Mutex<Option<SendReader>>,
    st: Mutex<CbState>,
    stopped: AtomicBool,
    /// An in-place media type change is running: drop callbacks, issue no requests.
    switching: AtomicBool,
    failed: AtomicBool,
    last_error: Mutex<String>,
    ts_source: AtomicU8,
    flushed: util::Event,
    first: util::Event,
}
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Shared {
    fn fail(&self, msg: String) {
        if self.failed.swap(true, Ordering::AcqRel) || self.stopped.load(Ordering::Acquire) {
            return;
        }
        crate::zlog!("capture: {msg}");
        if let Ok(mut e) = self.last_error.lock() {
            *e = msg.clone();
        }
        if let Ok(mut d) = self.sink.signal.lock() {
            d.on_device_gone();
        }
        self.sink.push_event(CaptureEvent::DeviceLost(msg));
        self.first.set();
    }

    fn device_age(&self, sample: &IMFSample) -> Option<u64> {
        let now100 = util::qpc_100ns();
        unsafe {
            if let Ok(t) = sample.GetUINT64(&MFSampleExtension_DeviceReferenceSystemTime) {
                self.ts_source.store(TimestampSource::DeviceReference as u8, Ordering::Relaxed);
                return (now100 >= t && now100 - t < 100_000_000).then(|| (now100 - t) * 100);
            }
            if let Ok(t) = sample.GetSampleTime() {
                let t = t as u64;
                if now100 >= t && now100 - t < 10_000_000 {
                    self.ts_source.store(TimestampSource::SampleTime as u8, Ordering::Relaxed);
                    return Some((now100 - t) * 100);
                }
            }
        }
        self.ts_source.store(TimestampSource::None as u8, Ordering::Relaxed);
        None
    }
}

// Every device activation / shutdown is counted and logged: each one can make Windows show
// its "camera on / camera off" notification, so Zero must not churn the device.
static DEVICE_OPENS: AtomicU32 = AtomicU32::new(0);
static DEVICE_CLOSES: AtomicU32 = AtomicU32::new(0);

/// (device activations, device shutdowns) since process start.
pub fn device_counts() -> (u32, u32) {
    (DEVICE_OPENS.load(Ordering::Relaxed), DEVICE_CLOSES.load(Ordering::Relaxed))
}

fn note_open(name: &str, why: &str) {
    let n = DEVICE_OPENS.fetch_add(1, Ordering::Relaxed) + 1;
    crate::zlog!("capture: DEVICE OPEN #{n} {name} ({why})");
}

fn note_close(name: &str) {
    let n = DEVICE_CLOSES.fetch_add(1, Ordering::Relaxed) + 1;
    crate::zlog!("capture: DEVICE CLOSE #{n} {name}");
}

thread_local! {
    static BOOSTED: Cell<bool> = const { Cell::new(false) };
}

fn boost_once() {
    BOOSTED.with(|b| {
        if !b.get() {
            b.set(true);
            util::boost_current_thread("Capture", THREAD_PRIORITY_HIGHEST);
        }
    });
}

#[implement(IMFSourceReaderCallback)]
struct ReaderCallback {
    sh: Arc<Shared>,
}

impl IMFSourceReaderCallback_Impl for ReaderCallback_Impl {
    fn OnReadSample(&self, hrstatus: HRESULT, _stream: u32, flags: u32, _ts: i64, psample: Ref<IMFSample>) -> Result<()> {
        let now = clock::now_ns();
        boost_once();
        let sh = &self.sh;
        if sh.stopped.load(Ordering::Acquire) || sh.switching.load(Ordering::Acquire) {
            return Ok(());
        }
        if hrstatus.is_err() {
            sh.fail(describe_hr(hrstatus));
            return Ok(());
        }
        let f = flags as i32;
        if f & MF_SOURCE_READERF_ERROR.0 != 0 {
            sh.fail("Capture stream error.".into());
            return Ok(());
        }
        if f & MF_SOURCE_READERF_ENDOFSTREAM.0 != 0 {
            sh.fail("Capture stream ended.".into());
            return Ok(());
        }
        if f & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 != 0 {
            if let Some(r) = sh.reader.lock().unwrap().as_ref() {
                if let Ok(mt) = unsafe { r.0.GetCurrentMediaType(FIRST_VIDEO) } {
                    let info = info_from_type(&mt);
                    crate::zlog!("capture: media type changed to {:?} {}x{}", info.format, info.width, info.height);
                    sh.st.lock().unwrap().info = info;
                }
            }
        }
        if let Some(sample) = psample.as_ref() {
            let (info, seq, probe) = {
                let mut st = sh.st.lock().unwrap(); // uncontended: OnReadSample calls are serialised
                st.seq += 1;
                (st.info, st.seq, st.seq == 1 || st.seq % st.probe_every == 0)
            };
            let device_age_ns = sh.device_age(sample);
            // Publish first, so the renderer never waits on the signal probe.
            let old = sh.sink.mailbox.put_returning(Frame { sample: sample.clone(), arrival_ns: now, device_age_ns, info, seq });
            sh.sink.stats.on_arrival(now, old.is_some());
            (sh.sink.wake)();
            drop(old); // release the replaced frame only after the renderer is awake
            // Signal probe (~60 us on a cold 1080p buffer, ~4x per second) runs after the frame is
            // already in the renderer's hands. Read-only lock of the same sample: the callback keeps
            // its own reference, so the buffer cannot be recycled while we read it.
            if probe {
                let p = unsafe { lock_sample(sample, &info) }.ok().and_then(|l| probe_frame(&l, &info));
                if let Ok(mut d) = sh.sink.signal.try_lock() {
                    match p {
                        Some(p) => d.on_probe(now, p),
                        None => d.on_frame(now),
                    }
                }
            } else if let Ok(mut d) = sh.sink.signal.try_lock() {
                d.on_frame(now);
            }
            if seq == 1 {
                sh.first.set();
            }
        }
        // Exactly one request in flight: issue the next one only now. The flags are checked
        // under the reader lock so `set_mode`/`stop` can fence off new requests.
        let g = sh.reader.lock().unwrap();
        if let Some(r) = g.as_ref() {
            if !sh.stopped.load(Ordering::Acquire) && !sh.switching.load(Ordering::Acquire) {
                if let Err(e) = unsafe { r.0.ReadSample(FIRST_VIDEO, 0, None, None, None, None) } {
                    drop(g);
                    sh.fail(describe_hr(e.code()));
                }
            }
        }
        Ok(())
    }

    fn OnFlush(&self, _stream: u32) -> Result<()> {
        self.sh.flushed.set();
        Ok(())
    }

    fn OnEvent(&self, _stream: u32, pevent: Ref<IMFMediaEvent>) -> Result<()> {
        if let Some(ev) = pevent.as_ref() {
            let t = unsafe { ev.GetType() }.unwrap_or(0) as i32;
            let status = unsafe { ev.GetStatus() }.unwrap_or(HRESULT(0));
            if t == MEVideoCaptureDeviceRemoved.0 {
                self.sh.fail("Capture card disconnected.".into());
            } else if t == MEVideoCaptureDevicePreempted.0 {
                self.sh.fail(IN_USE_MSG.into());
            } else if t == MEError.0 && !self.sh.switching.load(Ordering::Acquire) {
                self.sh.fail(describe_hr(if status.is_err() { status } else { E_FAIL }));
            }
        }
        Ok(())
    }
}

pub struct Capture {
    sh: Arc<Shared>,
    _cb: IMFSourceReaderCallback,
    reader: Option<IMFSourceReader>,
    source: Option<IMFMediaSource>,
    activate: Option<IMFActivate>,
    device: DeviceInfo,
    native: Vec<VideoMode>,
    info: FrameInfo,
    mode: VideoMode,
    decoder: bool,
    /// Reader created with converters enabled (only needed for MJPEG).
    converters: bool,
}
unsafe impl Send for Capture {}

impl Capture {
    /// Negotiated output format (decoder output for MJPEG modes).
    pub fn info(&self) -> FrameInfo {
        self.info
    }
    pub fn mode(&self) -> &VideoMode {
        &self.mode
    }
    pub fn device(&self) -> &DeviceInfo {
        &self.device
    }
    /// All native modes of the open device (read from the same activation, no extra open).
    pub fn native_modes(&self) -> &[VideoMode] {
        &self.native
    }
    /// True when an MJPEG decoder sits in the reader (compressed fallback path).
    pub fn uses_decoder(&self) -> bool {
        self.decoder
    }
    pub fn timestamp_source(&self) -> TimestampSource {
        match self.sh.ts_source.load(Ordering::Relaxed) {
            1 => TimestampSource::DeviceReference,
            2 => TimestampSource::SampleTime,
            3 => TimestampSource::None,
            _ => TimestampSource::Unknown,
        }
    }
    pub fn failed(&self) -> bool {
        self.sh.failed.load(Ordering::Acquire)
    }

    /// Activate the device ONCE, read its native modes from the media source, let `select`
    /// pick one, then start streaming it. (The trait's `open` is this with a fixed mode.)
    pub fn open_with(
        device: &DeviceInfo,
        sink: Arc<CaptureSink<Frame>>,
        select: &dyn Fn(&[VideoMode]) -> std::result::Result<usize, String>,
    ) -> std::result::Result<Capture, String> {
        ensure_mf().map_err(ctx("MFStartup"))?;
        let act = find_activate(device).map_err(|_| format!("Capture device not found: {}", device.name))?;
        let source: IMFMediaSource = unsafe { act.ActivateObject() }.map_err(ctx("activate device"))?;
        note_open(&device.name, "stream");
        let sh = Arc::new(Shared {
            sink: sink.clone(),
            reader: Mutex::new(None),
            st: Mutex::new(CbState {
                info: FrameInfo { format: PixelFormat::Other, width: 0, height: 0, alloc_height: 0, stride: 0 },
                seq: 0,
                probe_every: 15,
            }),
            stopped: AtomicBool::new(false),
            switching: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            last_error: Mutex::new(String::new()),
            ts_source: AtomicU8::new(0),
            flushed: util::Event::new_auto(),
            first: util::Event::new_manual(),
        });
        let cb: IMFSourceReaderCallback = ReaderCallback { sh: sh.clone() }.into();
        let placeholder = VideoMode { width: 0, height: 0, fps_num: 0, fps_den: 1, format: PixelFormat::Other, native_index: 0 };
        let mut cap = Capture {
            sh: sh.clone(),
            _cb: cb.clone(),
            reader: None,
            source: Some(source.clone()),
            activate: Some(act),
            device: device.clone(),
            native: Vec::new(),
            info: FrameInfo { format: PixelFormat::Other, width: 0, height: 0, alloc_height: 0, stride: 0 },
            mode: placeholder,
            decoder: false,
            converters: false,
        };
        let native = match unsafe { native_modes_of_source(&source) } {
            Ok(m) if !m.is_empty() => m,
            Ok(_) => {
                cap.stop();
                return Err(format!("{} reports no video modes", device.name));
            }
            Err(e) => {
                let msg = ctx("read modes")(e);
                cap.stop();
                return Err(msg);
            }
        };
        let idx = match select(&native) {
            Ok(i) if i < native.len() => i,
            Ok(_) => 0,
            Err(e) => {
                cap.stop();
                return Err(e);
            }
        };
        let mode = native[idx].clone();
        cap.native = native;
        let compressed = !mode.format.is_uncompressed();
        let r: std::result::Result<(IMFSourceReader, FrameInfo), String> = unsafe {
            (|| {
                let mut attrs: Option<IMFAttributes> = None;
                MFCreateAttributes(&mut attrs, 6).map_err(ctx("attributes"))?;
                let attrs = attrs.unwrap();
                let set = |k: &GUID, v: u32| attrs.SetUINT32(k, v).map_err(ctx("attributes"));
                attrs.SetUnknown(&MF_SOURCE_READER_ASYNC_CALLBACK, &cb).map_err(ctx("attributes"))?;
                set(&MF_LOW_LATENCY, 1)?;
                set(&MF_SOURCE_READER_DISABLE_CAMERA_PLUGINS, 1)?;
                set(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 0)?;
                set(&MF_READWRITE_DISABLE_CONVERTERS, if compressed { 0 } else { 1 })?;
                let reader = MFCreateSourceReaderFromMediaSource(&source, &attrs).map_err(ctx("create source reader"))?;
                reader.SetStreamSelection(ALL_STREAMS, false).map_err(ctx("select stream"))?;
                reader.SetStreamSelection(FIRST_VIDEO, true).map_err(ctx("select stream"))?;
                let info = apply_type(&reader, &mode, compressed, &device.name)?;
                Ok((reader, info))
            })()
        };
        let (reader, info) = match r {
            Ok(v) => v,
            Err(e) => {
                cap.stop();
                return Err(e);
            }
        };
        cap.info = info;
        cap.mode = mode.clone();
        cap.decoder = compressed;
        cap.converters = compressed;
        {
            let mut st = sh.st.lock().unwrap();
            st.info = info;
            st.probe_every = (mode.fps() / 4.0).round().max(1.0) as u64;
        }
        sink.stats.reset(mode.frame_interval_ns());
        sink.stopped.store(false, Ordering::Release);
        *sh.reader.lock().unwrap() = Some(SendReader(reader.clone()));
        cap.reader = Some(reader.clone());
        if let Err(e) = unsafe { reader.ReadSample(FIRST_VIDEO, 0, None, None, None, None) } {
            cap.stop();
            return Err(describe_hr(e.code()));
        }
        // Wait briefly for the first frame (or an async error such as "device in use") so the
        // caller gets a meaningful result. A card that streams nothing (no signal) just times out.
        sh.first.wait(1500);
        if sh.failed.load(Ordering::Acquire) {
            let msg = sh.last_error.lock().map(|e| e.clone()).unwrap_or_default();
            cap.stop();
            return Err(if msg.is_empty() { "Capture failed to start".into() } else { msg });
        }
        crate::zlog!(
            "capture: streaming {} {} -> {:?} {}x{} (visible h {}){}",
            device.name,
            mode.key(),
            info.format,
            info.width,
            info.alloc_height,
            info.height,
            if compressed { " via MJPEG decoder" } else { "" }
        );
        Ok(cap)
    }

    /// Switch the RUNNING stream to another mode without closing the device (no Windows
    /// camera on/off notification): fence off requests, flush, SetCurrentMediaType, resume.
    /// Fails (caller reopens) only for MJPEG on a reader created without converters.
    pub fn set_mode(&mut self, mode: &VideoMode) -> std::result::Result<(), String> {
        let t0 = clock::now_ns();
        let reader = self.reader.clone().ok_or("capture not open")?;
        let compressed = !mode.format.is_uncompressed();
        if compressed && !self.converters {
            return Err(format!("{} needs the MJPEG decoder (reader has converters off)", mode.key()));
        }
        let sh = self.sh.clone();
        {
            let _g = sh.reader.lock().unwrap();
            sh.switching.store(true, Ordering::Release);
        }
        unsafe {
            if reader.Flush(FIRST_VIDEO).is_ok() {
                sh.flushed.wait(1000);
            }
        }
        let info = match unsafe { apply_type(&reader, mode, compressed, &self.device.name) } {
            Ok(i) => i,
            Err(e) => {
                sh.switching.store(false, Ordering::Release);
                return Err(e);
            }
        };
        {
            let mut st = sh.st.lock().unwrap();
            st.info = info;
            st.seq = 0;
            st.probe_every = (mode.fps() / 4.0).round().max(1.0) as u64;
        }
        sh.sink.mailbox.clear();
        sh.sink.stats.reset(mode.frame_interval_ns());
        self.mode = mode.clone();
        self.info = info;
        self.decoder = compressed;
        {
            let g = sh.reader.lock().unwrap();
            sh.switching.store(false, Ordering::Release);
            if let Some(r) = g.as_ref() {
                unsafe { r.0.ReadSample(FIRST_VIDEO, 0, None, None, None, None) }.map_err(|e| describe_hr(e.code()))?;
            }
        }
        crate::zlog!(
            "capture: switched in place to {} -> {:?} {}x{} in {:.0} ms (device stays open)",
            mode.key(),
            info.format,
            info.width,
            info.height,
            clock::ms(clock::now_ns() - t0)
        );
        Ok(())
    }
}

/// Native modes straight from the media source's first video stream (no source reader).
unsafe fn native_modes_of_source(src: &IMFMediaSource) -> Result<Vec<VideoMode>> {
    unsafe {
        let pd = src.CreatePresentationDescriptor()?;
        let mut out = Vec::new();
        for i in 0..pd.GetStreamDescriptorCount()? {
            let mut selected = windows::core::BOOL(0);
            let mut sd: Option<IMFStreamDescriptor> = None;
            pd.GetStreamDescriptorByIndex(i, &mut selected, &mut sd)?;
            let Some(sd) = sd else { continue };
            let h = sd.GetMediaTypeHandler()?;
            if h.GetMajorType()? != MFMediaType_Video {
                continue;
            }
            for j in 0..h.GetMediaTypeCount()? {
                out.push(mode_from_type(&h.GetMediaTypeByIndex(j)?, j));
            }
            break;
        }
        Ok(out)
    }
}

/// Configure the reader's output for `mode` (native type; MJPEG: native type + decoder to YUY2/NV12).
unsafe fn apply_type(reader: &IMFSourceReader, mode: &VideoMode, compressed: bool, device_name: &str) -> std::result::Result<FrameInfo, String> {
    unsafe {
        let native = find_native_type(reader, mode).map_err(|_| format!("Mode {} is not offered by {device_name}", mode.key()))?;
        let rex: IMFSourceReaderEx = reader.cast().map_err(ctx("source reader ex"))?;
        if compressed {
            rex.SetNativeMediaType(FIRST_VIDEO, &native).map_err(ctx("set native type"))?;
            let mut ok = false;
            for sub in [MFVideoFormat_YUY2, MFVideoFormat_NV12] {
                let out = MFCreateMediaType().map_err(ctx("media type"))?;
                out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(ctx("media type"))?;
                out.SetGUID(&MF_MT_SUBTYPE, &sub).map_err(ctx("media type"))?;
                if reader.SetCurrentMediaType(FIRST_VIDEO, None, &out).is_ok() {
                    ok = true;
                    break;
                }
            }
            if !ok {
                return Err("No MJPEG decoder could output YUY2 or NV12".to_string());
            }
        } else {
            reader.SetCurrentMediaType(FIRST_VIDEO, None, &native).map_err(ctx("set media type"))?;
        }
        let cur = reader.GetCurrentMediaType(FIRST_VIDEO).map_err(ctx("get media type"))?;
        let info = info_from_type(&cur);
        if !matches!(info.format, PixelFormat::Yuy2 | PixelFormat::Nv12 | PixelFormat::Uyvy) {
            return Err(format!("Unsupported output format {:?}", info.format));
        }
        Ok(info)
    }
}

unsafe fn find_native_type(reader: &IMFSourceReader, mode: &VideoMode) -> Result<IMFMediaType> {
    let same = |m: &VideoMode| m.width == mode.width && m.height == mode.height && m.format == mode.format && (m.fps() - mode.fps()).abs() < 0.5;
    unsafe {
        if let Ok(mt) = reader.GetNativeMediaType(FIRST_VIDEO, mode.native_index) {
            if same(&mode_from_type(&mt, mode.native_index)) {
                return Ok(mt);
            }
        }
        let mut i = 0;
        while let Ok(mt) = reader.GetNativeMediaType(FIRST_VIDEO, i) {
            if same(&mode_from_type(&mt, i)) {
                return Ok(mt);
            }
            i += 1;
        }
    }
    Err(Error::new(E_FAIL, "mode not offered by the device"))
}

fn ctx(stage: &'static str) -> impl Fn(Error) -> String {
    move |e: Error| {
        let d = describe_hr(e.code());
        if d.starts_with("Capture error") { format!("{stage}: {}", util::hr_text(&e)) } else { d }
    }
}

impl CaptureBackend for Capture {
    type Frame = Frame;

    fn list_devices() -> Vec<DeviceInfo> {
        enum_activates()
            .unwrap_or_default()
            .iter()
            .map(|a| DeviceInfo {
                name: activate_string(a, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME),
                id: activate_string(a, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK),
            })
            .collect()
    }

    /// Activates the device (counted). The app avoids this: `open_with` reads the modes itself.
    fn list_modes(device: &DeviceInfo) -> std::result::Result<Vec<VideoMode>, String> {
        unsafe {
            let a = find_activate(device).map_err(|_| format!("device not found: {}", device.name))?;
            let src: IMFMediaSource = a.ActivateObject().map_err(ctx("activate device"))?;
            note_open(&device.name, "list modes");
            let reader = MFCreateSourceReaderFromMediaSource(&src, None).map_err(ctx("create source reader"));
            let modes = reader.as_ref().map(read_native_modes).unwrap_or_default();
            drop(reader);
            let _ = src.Shutdown();
            let _ = a.ShutdownObject();
            note_close(&device.name);
            Ok(modes)
        }
    }

    fn open(device: &DeviceInfo, mode: &VideoMode, sink: Arc<CaptureSink<Frame>>) -> std::result::Result<Self, String> {
        let want = mode.clone();
        Capture::open_with(device, sink, &move |native: &[VideoMode]| {
            native
                .iter()
                .position(|m| m.width == want.width && m.height == want.height && m.format == want.format && (m.fps() - want.fps()).abs() < 0.5)
                .ok_or_else(|| format!("Mode {} is not offered by the device", want.key()))
        })
    }

    fn stop(&mut self) {
        let sh = &self.sh;
        sh.stopped.store(true, Ordering::Release);
        sh.sink.stopped.store(true, Ordering::Release);
        let shared_reader = sh.reader.lock().unwrap().take();
        drop(shared_reader);
        if let Some(r) = self.reader.take() {
            unsafe {
                if r.Flush(ALL_STREAMS).is_ok() {
                    sh.flushed.wait(1000);
                }
            }
            drop(r);
        }
        if let Some(s) = self.source.take() {
            let _ = unsafe { s.Shutdown() };
        }
        if let Some(a) = self.activate.take() {
            let _ = unsafe { a.ShutdownObject() };
            note_close(&self.device.name);
        }
        sh.sink.mailbox.clear();
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop();
    }
}
