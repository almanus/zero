//! WASAPI audio bridge: capture card endpoint -> output endpoint, event-driven, smallest
//! glitch-free period (IAudioClient3), MMCSS "Pro Audio", drift-compensated ring buffer
//! with a configurable delay for A/V sync. OWNER: Windows audio/system agent.
//!
//! ```text
//!  capture endpoint ──event──> [capture thread] ──SPSC ring (f32 stereo, input rate)──>
//!      [render thread: cubic resampler (rate ratio x drift trim) -> fades -> gain] ──event──> output endpoint
//! ```
//! * Both endpoints run in shared mode with their own mix format. When the endpoint supports
//!   it, `IAudioClient3::InitializeSharedAudioStream` is used with the minimum engine period;
//!   otherwise the classic `IAudioClient::Initialize` (engine default period, minimum buffer).
//! * The render thread keeps only `render_periods` periods queued in the output buffer (not the
//!   whole buffer) and controls the ring so that its *low-water mark* (fill just before each
//!   capture packet lands, minus what the next render pass needs) sits at
//!   `margin_ms + delay_ms`. Small errors (clock drift between the card and the output device,
//!   delay slider nudges) are trimmed by a tiny resample-ratio change (at most 0.4 %, a few
//!   cents, inaudible); big jumps (delay changed by more than 15 ms) fade out over 3 ms, skip
//!   or insert, and fade back in. Underruns hold-and-decay instead of clicking, then re-prime.
//! * The audio threads never lock, allocate or log. A supervisor thread owns setup, logging,
//!   device loss (retry every 2 s) and default-output changes.
use super::util::ComGuard;
use crate::core::config::AudioCfg;
use crate::core::ui_model::AudioDevice;
use crate::platform::AudioBackend;
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_ENGINE_PERIODICITY_LOCKED, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, DEVICE_STATE_ACTIVE, EDataFlow, IAudioCaptureClient, IAudioClient, IAudioClient3, IAudioRenderClient,
    IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eCapture, eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ};
use windows::Win32::System::Threading::{AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, SetEvent, WaitForSingleObject};
use windows::core::{HRESULT, Interface, w};

// =============================================================================================
// Public tuning / stats
// =============================================================================================

/// Low-level knobs (defaults are the smallest glitch-free values measured on the target PC).
/// Environment overrides for experiments: `ZERO_AUDIO_MARGIN_MS`, `ZERO_AUDIO_RENDER_PERIODS`,
/// `ZERO_AUDIO_LEGACY=1` (skip IAudioClient3).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AudioTuning {
    /// Jitter margin kept in the ring above what the next render pass needs (ms).
    pub margin_ms: f32,
    /// Initial output buffer fill target in output engine periods (1.0 ..= whole buffer). If a
    /// write is ever late enough for the output to run dry, the bridge adds half a period (up
    /// to two periods) for the rest of the session.
    pub render_periods: f32,
    /// Use IAudioClient3 minimum engine periods when the endpoint supports them.
    pub low_latency: bool,
}

impl Default for AudioTuning {
    fn default() -> Self {
        AudioTuning { margin_ms: 1.0, render_periods: 1.0, low_latency: true }
    }
}

impl AudioTuning {
    pub fn from_env() -> Self {
        let mut t = AudioTuning::default();
        if let Some(v) = std::env::var("ZERO_AUDIO_MARGIN_MS").ok().and_then(|s| s.parse::<f32>().ok()) {
            t.margin_ms = v.clamp(0.0, 50.0);
        }
        if let Some(v) = std::env::var("ZERO_AUDIO_RENDER_PERIODS").ok().and_then(|s| s.parse::<f32>().ok()) {
            t.render_periods = v.clamp(1.0, 16.0);
        }
        if std::env::var("ZERO_AUDIO_LEGACY").map(|v| v == "1").unwrap_or(false) {
            t.low_latency = false;
        }
        t
    }
}

/// Shared-mode engine periods an endpoint supports (frames), from IAudioClient3.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EnginePeriods {
    pub default: u32,
    pub fundamental: u32,
    pub min: u32,
    pub max: u32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct EndpointInfo {
    pub name: String,
    pub id: String,
    pub rate: u32,
    pub channels: u16,
    /// "f32", "s16", "s24", "s32".
    pub format: &'static str,
    /// Supported engine periods (None when IAudioClient3 is unavailable).
    pub periods: Option<EnginePeriods>,
    /// Achieved engine period (frames).
    pub period_frames: u32,
    /// Endpoint buffer size (frames).
    pub buffer_frames: u32,
    /// True when initialised through IAudioClient3 (low-latency path).
    pub low_latency: bool,
    /// IAudioClient::GetStreamLatency (ms).
    pub stream_latency_ms: f32,
}

impl EndpointInfo {
    pub fn period_ms(&self) -> f32 {
        if self.rate == 0 { 0.0 } else { self.period_frames as f32 * 1000.0 / self.rate as f32 }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AudioStats {
    pub running: bool,
    pub input: EndpointInfo,
    pub output: EndpointInfo,
    /// Output buffer fill target in use (frames; may have grown after late writes).
    pub render_target_frames: u32,
    /// Configured jitter margin (ms).
    pub margin_ms: f32,
    /// Margin in use: configured + learned from underruns this session (ms).
    pub effective_margin_ms: f32,
    pub delay_ms: u32,
    /// Render passes that ran out of input (each one = an audible gap).
    pub underruns: u64,
    /// Capture packets that did not fit into the ring (frames dropped).
    pub overruns: u64,
    pub overrun_frames: u64,
    /// Capture packets flagged DATA_DISCONTINUITY by WASAPI (glitch before the bridge).
    pub capture_glitches: u64,
    /// Fade-skip / fade-insert jumps (delay changes > 15 ms, or a large drift error).
    pub resyncs: u64,
    pub restarts: u64,
    /// Current resample-ratio trim (ppm).
    pub drift_ppm: f32,
    /// Slow (integral) part of the trim = estimated clock drift between the devices (ppm).
    pub drift_estimate_ppm: f32,
    /// Average ring fill at render passes, before the pass consumes (ms, includes the delay).
    pub ring_avg_ms: f32,
    /// Mean time a frame waits in the ring between its capture packet landing and the render
    /// pass that takes it (ms, includes the delay). This is the ring's share of the latency.
    pub ring_latency_ms: f32,
    /// Lowest spare ring fill over the last 100 ms block (ms beyond the render need).
    pub ring_min_ms: f32,
    /// Input level over the last 250 ms (dBFS, -120 = digital silence).
    pub input_rms_dbfs: f32,
    pub frames_in: u64,
    pub frames_out: u64,
    /// Output writes that came so late that the output buffer must have run dry (an audible
    /// gap that happened after the bridge, inferred from padding 0 + elapsed time).
    pub output_late_writes: u64,
    /// Capture packets WASAPI flagged as silent (the source sent digital silence).
    pub silent_packets: u64,
    /// Input peak over the last 250 ms (dBFS, -120 = digital silence).
    pub input_peak_dbfs: f32,
    /// Both audio threads registered with MMCSS "Pro Audio".
    pub mmcss: bool,
    pub last_error: String,
}

// =============================================================================================
// Small Win32 helpers
// =============================================================================================

struct Ev(HANDLE);
// Event handles are process-wide kernel objects; SetEvent/Wait are thread-safe.
unsafe impl Send for Ev {}
unsafe impl Sync for Ev {}
impl Ev {
    fn new() -> Result<Ev, String> {
        unsafe { CreateEventW(None, false, false, None) }.map(Ev).map_err(|e| format!("CreateEvent: {e}"))
    }
    fn set(&self) {
        unsafe {
            let _ = SetEvent(self.0);
        }
    }
    /// True if signalled, false on timeout.
    fn wait(&self, ms: u32) -> bool {
        unsafe { WaitForSingleObject(self.0, ms) == WAIT_OBJECT_0 }
    }
}
impl Drop for Ev {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct Mmcss(HANDLE);
impl Mmcss {
    fn enter() -> Option<Mmcss> {
        let mut idx = 0u32;
        unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut idx) }.ok().map(Mmcss)
    }
}
impl Drop for Mmcss {
    fn drop(&mut self) {
        unsafe {
            let _ = AvRevertMmThreadCharacteristics(self.0);
        }
    }
}

/// Owns a CoTaskMem-allocated mix format.
struct MixFormat(*mut WAVEFORMATEX);
impl Drop for MixFormat {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0 as *const _)) };
        }
    }
}

#[inline]
fn store_f32(a: &AtomicU32, v: f32) {
    a.store(v.to_bits(), Ordering::Relaxed);
}
#[inline]
fn load_f32(a: &AtomicU32) -> f32 {
    f32::from_bits(a.load(Ordering::Relaxed))
}

fn hr_text(hr: i32) -> String {
    let known = match hr as u32 {
        0x8889_0004 => "device unplugged or disabled",
        0x8889_000A => "device in use by an exclusive-mode app",
        0x8889_0010 => "Windows audio service not running",
        0x8007_0102 => "no audio data for several seconds",
        _ => "",
    };
    let m = if known.is_empty() { windows::core::Error::from_hresult(HRESULT(hr)).message() } else { known.to_string() };
    if m.is_empty() { format!("0x{:08X}", hr as u32) } else { format!("{m} (0x{:08X})", hr as u32) }
}

// =============================================================================================
// Sample formats
// =============================================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SampleFmt {
    F32,
    I16,
    I24,
    I32,
}

#[derive(Clone, Copy, Debug)]
struct Fmt {
    rate: u32,
    channels: u16,
    block_align: usize,
    bytes_per_sample: usize,
    sample: SampleFmt,
}

impl Fmt {
    fn name(&self) -> &'static str {
        match self.sample {
            SampleFmt::F32 => "f32",
            SampleFmt::I16 => "s16",
            SampleFmt::I24 => "s24",
            SampleFmt::I32 => "s32",
        }
    }
}

/// Parse a (possibly extensible) WAVEFORMATEX.
fn parse_format(p: *const WAVEFORMATEX) -> Result<Fmt, String> {
    if p.is_null() {
        return Err("no mix format".into());
    }
    let wf: WAVEFORMATEX = unsafe { std::ptr::read_unaligned(p) };
    let tag = wf.wFormatTag as u32;
    let bits = wf.wBitsPerSample as usize;
    let (rate, channels, block_align) = (wf.nSamplesPerSec, wf.nChannels, wf.nBlockAlign as usize);
    let is_float = if tag == WAVE_FORMAT_EXTENSIBLE && wf.cbSize >= 22 {
        let ext: WAVEFORMATEXTENSIBLE = unsafe { std::ptr::read_unaligned(p as *const WAVEFORMATEXTENSIBLE) };
        let sub = ext.SubFormat;
        if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
            true
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
            false
        } else {
            return Err(format!("unsupported mix subformat {sub:?}"));
        }
    } else if tag == WAVE_FORMAT_IEEE_FLOAT {
        true
    } else if tag == 1 {
        false
    } else {
        return Err(format!("unsupported mix format tag {tag}"));
    };
    let sample = match (is_float, bits) {
        (true, 32) => SampleFmt::F32,
        (false, 16) => SampleFmt::I16,
        (false, 24) => SampleFmt::I24,
        (false, 32) => SampleFmt::I32,
        _ => return Err(format!("unsupported sample format ({} {bits}-bit)", if is_float { "float" } else { "pcm" })),
    };
    let bps = bits / 8;
    if rate == 0 || channels == 0 || block_align < bps * channels as usize {
        return Err(format!("invalid mix format ({rate} Hz, {channels} ch, align {block_align})"));
    }
    Ok(Fmt { rate, channels, block_align, bytes_per_sample: bps, sample })
}

#[inline]
unsafe fn read_sample(p: *const u8, s: SampleFmt) -> f32 {
    unsafe {
        match s {
            SampleFmt::F32 => std::ptr::read_unaligned(p as *const f32),
            SampleFmt::I16 => std::ptr::read_unaligned(p as *const i16) as f32 * (1.0 / 32768.0),
            SampleFmt::I24 => {
                let v = (*p as i32) | ((*p.add(1) as i32) << 8) | ((*p.add(2) as i8 as i32) << 16);
                v as f32 * (1.0 / 8_388_608.0)
            }
            SampleFmt::I32 => std::ptr::read_unaligned(p as *const i32) as f32 * (1.0 / 2_147_483_648.0),
        }
    }
}

#[inline]
unsafe fn write_sample(p: *mut u8, s: SampleFmt, v: f32) {
    let v = if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 };
    unsafe {
        match s {
            SampleFmt::F32 => std::ptr::write_unaligned(p as *mut f32, v),
            SampleFmt::I16 => std::ptr::write_unaligned(p as *mut i16, (v * 32767.0).round() as i16),
            SampleFmt::I24 => {
                let i = (v * 8_388_607.0).round() as i32;
                *p = i as u8;
                *p.add(1) = (i >> 8) as u8;
                *p.add(2) = (i >> 16) as u8;
            }
            SampleFmt::I32 => std::ptr::write_unaligned(p as *mut i32, (v as f64 * 2_147_483_647.0).round() as i32),
        }
    }
}

/// Frame `i` of an interleaved device buffer as stereo (mono is duplicated, extra channels ignored).
#[inline]
unsafe fn read_frame(data: *const u8, i: usize, f: &Fmt) -> [f32; 2] {
    unsafe {
        let base = data.add(i * f.block_align);
        let l = read_sample(base, f.sample);
        let r = if f.channels >= 2 { read_sample(base.add(f.bytes_per_sample), f.sample) } else { l };
        [if l.is_finite() { l } else { 0.0 }, if r.is_finite() { r } else { 0.0 }]
    }
}

/// Write a stereo frame into an interleaved device buffer (L/R to the first two channels,
/// silence on the rest; a mono device gets (L+R)/2).
#[inline]
unsafe fn write_frame(data: *mut u8, i: usize, f: &Fmt, l: f32, r: f32) {
    unsafe {
        let base = data.add(i * f.block_align);
        if f.channels == 1 {
            write_sample(base, f.sample, 0.5 * (l + r));
            return;
        }
        write_sample(base, f.sample, l);
        write_sample(base.add(f.bytes_per_sample), f.sample, r);
        for c in 2..f.channels as usize {
            write_sample(base.add(c * f.bytes_per_sample), f.sample, 0.0);
        }
    }
}

unsafe fn write_silence(data: *mut u8, from: usize, to: usize, f: &Fmt) {
    if to > from {
        unsafe { std::ptr::write_bytes(data.add(from * f.block_align), 0, (to - from) * f.block_align) };
    }
}

// =============================================================================================
// Lock-free SPSC ring of stereo f32 frames
// =============================================================================================

struct Ring {
    buf: Box<[UnsafeCell<[f32; 2]>]>,
    mask: usize,
    /// Consumer position (frames, wrapping).
    head: AtomicUsize,
    /// Producer position (frames, wrapping).
    tail: AtomicUsize,
}
// Safety: slots in [head, tail) are only read by the consumer, slots outside only written by
// the producer; positions are published with Release and read with Acquire.
unsafe impl Sync for Ring {}
unsafe impl Send for Ring {}

impl Ring {
    fn with_capacity(min_frames: usize) -> Arc<Ring> {
        let cap = min_frames.max(1024).next_power_of_two();
        let buf: Vec<UnsafeCell<[f32; 2]>> = (0..cap).map(|_| UnsafeCell::new([0.0; 2])).collect();
        Arc::new(Ring { buf: buf.into_boxed_slice(), mask: cap - 1, head: AtomicUsize::new(0), tail: AtomicUsize::new(0) })
    }
    fn split(self: &Arc<Ring>) -> (Producer, Consumer) {
        (Producer { ring: self.clone(), tail: 0 }, Consumer { ring: self.clone(), head: 0, avail: 0 })
    }
}

struct Producer {
    ring: Arc<Ring>,
    tail: usize,
}
impl Producer {
    #[inline]
    fn free(&self) -> usize {
        let head = self.ring.head.load(Ordering::Acquire);
        (self.ring.mask + 1).saturating_sub(self.tail.wrapping_sub(head))
    }
    /// Write frame `i` past the current tail (caller guarantees `i < free()`).
    #[inline]
    fn write(&mut self, i: usize, f: [f32; 2]) {
        let idx = self.tail.wrapping_add(i) & self.ring.mask;
        if let Some(slot) = self.ring.buf.get(idx) {
            unsafe { *slot.get() = f };
        }
    }
    #[inline]
    fn commit(&mut self, n: usize) {
        self.tail = self.tail.wrapping_add(n);
        self.ring.tail.store(self.tail, Ordering::Release);
    }
}

struct Consumer {
    ring: Arc<Ring>,
    head: usize,
    /// Frames known to be readable without re-reading `tail`.
    avail: usize,
}
impl Consumer {
    #[inline]
    fn available(&mut self) -> usize {
        self.avail = self.ring.tail.load(Ordering::Acquire).wrapping_sub(self.head);
        self.avail
    }
    #[inline]
    fn pop(&mut self) -> Option<[f32; 2]> {
        if self.avail == 0 && self.available() == 0 {
            return None;
        }
        let f = self.ring.buf.get(self.head & self.ring.mask).map(|s| unsafe { *s.get() }).unwrap_or([0.0; 2]);
        self.head = self.head.wrapping_add(1);
        self.avail -= 1;
        Some(f)
    }
    fn skip(&mut self, n: usize) {
        let k = n.min(self.available());
        self.head = self.head.wrapping_add(k);
        self.avail -= k;
    }
    #[inline]
    fn publish(&self) {
        self.ring.head.store(self.head, Ordering::Release);
    }
}

// =============================================================================================
// Render-side DSP: resampler + drift/delay control + fades + gain
// =============================================================================================

// PI controller on the ring low-water mark. The plant is an integrator (a ratio error of r
// drains/fills the ring by 1000*r ms per second), so with KP = 0.0004/ms the fast pole is
// ~2.5 s; KI is kept small enough for an over-damped loop (no overshoot below the margin),
// and the integral only learns while the error is small (no wind-up after priming/resyncs).
const KP: f64 = 0.0004; // ratio per ms of error
const KI: f64 = 0.000_002; // ratio per ms per 100 ms block
const KI_WINDOW_MS: f64 = 2.0;
const MAX_I: f64 = 0.001;
const MAX_ADJ: f64 = 0.004;
const RESYNC_MS: f64 = 15.0;
const BLOCK_SECS: f64 = 0.1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// Output silence until the ring holds target + one capture packet.
    Priming,
    /// Consume at zero gain for one block to find the real low-water mark, then drop the
    /// excess (inaudible, the gain is 0) and fade in.
    Measuring,
    Playing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
    None,
    Skip(usize),
    Reprime,
}

#[inline]
fn hermite(x0: f32, x1: f32, x2: f32, x3: f32, t: f32) -> f32 {
    let c1 = 0.5 * (x2 - x0);
    let c2 = x0 - 2.5 * x1 + 2.0 * x2 - 0.5 * x3;
    let c3 = 0.5 * (x3 - x0) + 1.5 * (x1 - x2);
    ((c3 * t + c2) * t + c1) * t + x1
}

struct Dsp {
    in_rate: f64,
    step_nom: f64,
    margin_frames: f64,
    /// Extra fill required to leave the priming state (one capture packet).
    prime_extra: f64,
    hist: [[f32; 2]; 4],
    frac: f64,
    adj: f64,
    integral: f64,
    mode: Mode,
    pending: Pending,
    starved: bool,
    fade: f32,
    fade_target: f32,
    fade_step: f32,
    gain: f32,
    gain_step: f32,
    settle: u32,
    block_len: usize,
    block_frames: usize,
    block_min: i64,
    fill_sum: f64,
    fill_n: u32,
    res_sum: f64,
    /// Margin learned from underruns this session (frames), capped at two capture packets.
    extra_margin: f64,
    margin_bump: f64,
    max_extra_margin: f64,
    /// Block minima of the last RECENT_BLOCKS blocks (ring).
    recent: [i64; RECENT_BLOCKS],
    recent_n: usize,
    recent_i: usize,
}

const RECENT_BLOCKS: usize = 20;

impl Dsp {
    fn reset_recent(&mut self) {
        self.recent_n = 0;
        self.recent_i = 0;
    }

    fn push_recent(&mut self, v: i64) {
        if let Some(slot) = self.recent.get_mut(self.recent_i) {
            *slot = v;
        }
        self.recent_i = (self.recent_i + 1) % RECENT_BLOCKS;
        self.recent_n = (self.recent_n + 1).min(RECENT_BLOCKS);
    }

    fn new(in_rate: u32, out_rate: u32, margin_ms: f32, in_period: u32, initial_gain: f32) -> Dsp {
        let in_rate_f = in_rate as f64;
        let step_nom = in_rate_f / out_rate as f64;
        Dsp {
            in_rate: in_rate_f,
            step_nom,
            margin_frames: margin_ms as f64 * in_rate_f / 1000.0,
            prime_extra: in_period as f64,
            hist: [[0.0; 2]; 4],
            frac: 0.0,
            adj: 0.0,
            integral: 0.0,
            mode: Mode::Priming,
            pending: Pending::None,
            starved: false,
            fade: 0.0,
            fade_target: 0.0,
            fade_step: 1.0 / (0.003 * out_rate as f32),
            gain: initial_gain,
            gain_step: 1.0 / (0.010 * out_rate as f32),
            settle: 0,
            block_len: ((out_rate as f64 * BLOCK_SECS) as usize).max(1),
            block_frames: 0,
            block_min: i64::MAX,
            fill_sum: 0.0,
            fill_n: 0,
            res_sum: 0.0,
            extra_margin: 0.0,
            margin_bump: in_period as f64 * 0.5,
            max_extra_margin: in_period as f64 * 2.0,
            recent: [0; RECENT_BLOCKS],
            recent_n: 0,
            recent_i: 0,
        }
    }

    #[inline]
    fn advance(&mut self, cons: &mut Consumer) {
        let f = if self.starved {
            None
        } else {
            let p = cons.pop();
            if p.is_none() {
                self.starved = true;
            }
            p
        };
        // Starved: hold the last value and decay it fast (~0.2 ms) instead of stepping to 0.
        let f = f.unwrap_or([self.hist[3][0] * 0.9, self.hist[3][1] * 0.9]);
        self.hist = [self.hist[1], self.hist[2], self.hist[3], f];
    }

    fn execute_pending(&mut self, cons: &mut Consumer) {
        match self.pending {
            Pending::Skip(n) => {
                cons.skip(n);
                self.fade_target = 1.0;
                self.settle = 3;
            }
            Pending::Reprime => self.mode = Mode::Priming,
            Pending::None => {}
        }
        self.pending = Pending::None;
        self.block_min = i64::MAX;
        self.reset_recent();
    }

    /// Lowest block minimum over the recent window (the level is only drained when the whole
    /// window had spare frames; deficits are corrected from the current block at once).
    fn recent_min(&self, current: i64) -> i64 {
        self.recent.iter().take(self.recent_n).copied().fold(current, i64::min)
    }

    /// Produce `n` output frames into `out` (device format). Never blocks or allocates.
    fn process(&mut self, out: *mut u8, n: usize, f: &Fmt, cons: &mut Consumer, sh: &Shared) {
        let delay_ms = sh.delay_ms.load(Ordering::Relaxed).min(500) as f64;
        let target = self.margin_frames + self.extra_margin + delay_ms * self.in_rate / 1000.0;
        let vol = load_f32(&sh.volume).clamp(0.0, 1.0);
        let gain_target = if sh.muted.load(Ordering::Relaxed) { 0.0 } else { vol * vol };
        let step = self.step_nom * (1.0 + self.adj);
        let avail = cons.available();
        let need = (n as f64 * step).ceil() as i64 + 2;
        let slack = avail as i64 - need;
        self.fill_sum += avail as f64;
        self.fill_n += 1;
        // Age of the newest captured frame + what is left behind after this pass.
        let age_ms = crate::core::clock::now_ns().saturating_sub(sh.last_push_ns.load(Ordering::Relaxed)) as f64 / 1e6;
        self.res_sum += age_ms.min(1000.0) + (avail as f64 - n as f64 * step).max(0.0) * 1000.0 / self.in_rate;
        if slack < self.block_min {
            self.block_min = slack;
        }

        let mut i = 0usize;
        if self.mode == Mode::Priming {
            if slack as f64 >= target + self.prime_extra {
                self.mode = Mode::Measuring;
                self.fade = 0.0;
                self.fade_target = 0.0;
                self.block_frames = 0;
                self.block_min = slack;
                self.fill_sum = 0.0;
                self.fill_n = 0;
                self.res_sum = 0.0;
                for _ in 0..3 {
                    self.advance(cons);
                }
            } else {
                unsafe { write_silence(out, 0, n, f) };
                i = n;
            }
        }
        while i < n {
            if self.mode == Mode::Priming {
                unsafe { write_silence(out, i, n, f) };
                break;
            }
            let t = self.frac as f32;
            let [x0, x1, x2, x3] = self.hist;
            let l = hermite(x0[0], x1[0], x2[0], x3[0], t);
            let r = hermite(x0[1], x1[1], x2[1], x3[1], t);
            if self.fade != self.fade_target {
                if self.fade < self.fade_target {
                    self.fade = (self.fade + self.fade_step).min(self.fade_target);
                } else {
                    self.fade = (self.fade - self.fade_step).max(self.fade_target);
                }
                if self.fade <= 0.0 && self.pending != Pending::None {
                    self.execute_pending(cons);
                }
            }
            if self.gain != gain_target {
                if self.gain < gain_target {
                    self.gain = (self.gain + self.gain_step).min(gain_target);
                } else {
                    self.gain = (self.gain - self.gain_step).max(gain_target);
                }
            }
            let g = self.fade * self.gain;
            unsafe { write_frame(out, i, f, l * g, r * g) };
            self.frac += step;
            while self.frac >= 1.0 {
                self.frac -= 1.0;
                self.advance(cons);
            }
            i += 1;
        }
        cons.publish();

        if self.starved {
            sh.underruns.fetch_add(1, Ordering::Relaxed);
            self.starved = false;
            self.mode = Mode::Priming;
            self.fade = 0.0;
            self.fade_target = 0.0;
            self.pending = Pending::None;
            self.reset_recent();
            // Something (packet timing jitter, a capture packet landing just after the render
            // pass, a DPC spike) beat the margin: learn a bigger one for this session.
            self.extra_margin = (self.extra_margin + self.margin_bump).min(self.max_extra_margin);
            store_f32(&sh.margin_eff_ms, ((self.margin_frames + self.extra_margin) * 1000.0 / self.in_rate) as f32);
        }

        self.block_frames += n;
        if self.block_frames >= self.block_len {
            self.end_block(target, cons, sh);
        }
    }

    fn end_block(&mut self, target: f64, cons: &mut Consumer, sh: &Shared) {
        let ms_per_frame = 1000.0 / self.in_rate;
        let min_slack = if self.block_min == i64::MAX { 0 } else { self.block_min };
        let publish_ring = self.mode == Mode::Playing && self.pending == Pending::None;
        if self.mode == Mode::Measuring {
            let excess = min_slack as f64 - target;
            if excess >= 1.0 {
                cons.skip(excess as usize);
                cons.publish();
            }
            self.mode = Mode::Playing;
            self.fade_target = 1.0;
            self.settle = 1;
            self.reset_recent();
        } else if self.mode == Mode::Playing && self.pending == Pending::None {
            if self.settle > 0 {
                self.settle -= 1;
            } else {
                let low = if (min_slack as f64) < target { min_slack } else { self.recent_min(min_slack) };
                self.push_recent(min_slack);
                let err_frames = low as f64 - target;
                let err_ms = err_frames * ms_per_frame;
                if err_ms.abs() > RESYNC_MS {
                    self.pending = if err_frames > 0.0 { Pending::Skip(err_frames as usize) } else { Pending::Reprime };
                    self.fade_target = 0.0;
                    self.adj = self.integral;
                    sh.resyncs.fetch_add(1, Ordering::Relaxed);
                } else {
                    if err_ms.abs() < KI_WINDOW_MS {
                        self.integral = (self.integral + KI * err_ms).clamp(-MAX_I, MAX_I);
                    }
                    self.adj = (KP * err_ms + self.integral).clamp(-MAX_ADJ, MAX_ADJ);
                }
            }
        }
        // Ring figures only mean something while playing (priming/measuring fill up or trim).
        if self.fill_n > 0 && publish_ring {
            store_f32(&sh.ring_avg_ms, (self.fill_sum / self.fill_n as f64 * ms_per_frame) as f32);
            store_f32(&sh.ring_lat_ms, (self.res_sum / self.fill_n as f64) as f32);
            store_f32(&sh.ring_min_ms, (min_slack as f64 * ms_per_frame) as f32);
        }
        store_f32(&sh.drift_ppm, (self.adj * 1e6) as f32);
        store_f32(&sh.drift_est_ppm, (self.integral * 1e6) as f32);
        self.block_frames = 0;
        self.block_min = i64::MAX;
        self.fill_sum = 0.0;
        self.fill_n = 0;
        self.res_sum = 0.0;
    }
}

// =============================================================================================
// Shared state, endpoints
// =============================================================================================

#[derive(Default)]
struct Info {
    running: bool,
    input: EndpointInfo,
    output: EndpointInfo,
    margin_ms: f32,
    last_error: String,
}

struct Shared {
    stop: AtomicBool,
    /// Wakes the supervisor (stop request or stream failure).
    wake: Ev,
    volume: AtomicU32,
    muted: AtomicBool,
    delay_ms: AtomicU32,
    underruns: AtomicU64,
    overruns: AtomicU64,
    overrun_frames: AtomicU64,
    glitches: AtomicU64,
    resyncs: AtomicU64,
    restarts: AtomicU64,
    drift_ppm: AtomicU32,
    drift_est_ppm: AtomicU32,
    ring_avg_ms: AtomicU32,
    ring_lat_ms: AtomicU32,
    /// Configured margin + what this session learned from underruns (ms).
    margin_eff_ms: AtomicU32,
    /// Output fill target in use (frames), owned by the render thread.
    render_target: AtomicU32,
    /// clock::now_ns() of the latest capture push.
    last_push_ns: AtomicU64,
    ring_min_ms: AtomicU32,
    rms_dbfs: AtomicU32,
    frames_in: AtomicU64,
    frames_out: AtomicU64,
    late_writes: AtomicU64,
    silent_packets: AtomicU64,
    peak_dbfs: AtomicU32,
    mmcss_threads: AtomicU32,
    /// Test hook: the capture thread fails as if the device was unplugged.
    fault: AtomicBool,
    /// Written by the supervisor only; read by latency_info()/stats(). Never touched by the
    /// audio threads.
    info: Mutex<Info>,
}

fn enumerator() -> Result<IMMDeviceEnumerator, String> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(|e| format!("MMDeviceEnumerator: {e}"))
}

fn endpoint_id(dev: &IMMDevice) -> String {
    unsafe {
        match dev.GetId() {
            Ok(p) => {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const _));
                s
            }
            Err(_) => String::new(),
        }
    }
}

fn endpoint_name(dev: &IMMDevice) -> String {
    unsafe {
        let Ok(store) = dev.OpenPropertyStore(STGM_READ) else { return String::new() };
        let Ok(mut pv) = store.GetValue(&PKEY_Device_FriendlyName) else { return String::new() };
        let s = match PropVariantToStringAlloc(&pv) {
            Ok(p) => {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const _));
                s
            }
            Err(_) => String::new(),
        };
        let _ = PropVariantClear(&mut pv);
        s
    }
}

struct Endpoint {
    name: String,
    id: String,
    dev: IMMDevice,
}

fn endpoints(en: &IMMDeviceEnumerator, flow: EDataFlow) -> Vec<Endpoint> {
    let mut out = Vec::new();
    unsafe {
        let Ok(col) = en.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) else { return out };
        let n = col.GetCount().unwrap_or(0);
        for i in 0..n {
            if let Ok(dev) = col.Item(i) {
                out.push(Endpoint { name: endpoint_name(&dev), id: endpoint_id(&dev), dev });
            }
        }
    }
    out
}

fn list(flow: EDataFlow) -> Vec<AudioDevice> {
    let _com = ComGuard::init_mta();
    match enumerator() {
        Ok(en) => endpoints(&en, flow).into_iter().map(|e| AudioDevice { name: e.name, id: e.id }).collect(),
        Err(_) => vec![],
    }
}

/// Exact (case-insensitive) name match first, then substring.
fn pick_by_name(list: &[Endpoint], wanted: &str) -> Option<usize> {
    let w = wanted.trim().to_lowercase();
    if w.is_empty() {
        return None;
    }
    list.iter().position(|e| e.name.to_lowercase() == w || e.id == wanted).or_else(|| list.iter().position(|e| e.name.to_lowercase().contains(&w)))
}

enum OpenError {
    /// No usable capture endpoint (start() fails fast with this on the first attempt).
    NoInput(String),
    Other(String),
}

impl OpenError {
    fn text(&self) -> &str {
        match self {
            OpenError::NoInput(s) | OpenError::Other(s) => s,
        }
    }
}

fn resolve_input(en: &IMMDeviceEnumerator, cfg_input: &str, video_name: &str) -> Result<Endpoint, OpenError> {
    let mut list = endpoints(en, eCapture);
    let idx = if !cfg_input.trim().is_empty() {
        pick_by_name(&list, cfg_input).ok_or_else(|| OpenError::NoInput(format!("audio input \"{cfg_input}\" not found")))?
    } else if !video_name.trim().is_empty() {
        let v = video_name.trim().to_lowercase();
        list.iter()
            .position(|e| e.name.to_lowercase().contains(&v))
            .ok_or_else(|| OpenError::NoInput(format!("no audio input belonging to \"{video_name}\"")))?
    } else {
        return Err(OpenError::NoInput("no audio input configured".into()));
    };
    Ok(list.swap_remove(idx))
}

/// Returns (endpoint, follows_default).
fn resolve_output(en: &IMMDeviceEnumerator, cfg_output: &str) -> Result<(Endpoint, bool), OpenError> {
    if !cfg_output.trim().is_empty() {
        let mut list = endpoints(en, eRender);
        if let Some(i) = pick_by_name(&list, cfg_output) {
            return Ok((list.swap_remove(i), false));
        }
        // Configured output missing: fall back to the default (logged by the supervisor).
    }
    let dev = unsafe { en.GetDefaultAudioEndpoint(eRender, eConsole) }.map_err(|e| OpenError::Other(format!("no default audio output: {e}")))?;
    Ok((Endpoint { name: endpoint_name(&dev), id: endpoint_id(&dev), dev }, true))
}

fn default_output_id(en: &IMMDeviceEnumerator) -> Option<String> {
    unsafe { en.GetDefaultAudioEndpoint(eRender, eConsole) }.ok().map(|d| endpoint_id(&d))
}

struct Opened {
    client: IAudioClient,
    fmt: Fmt,
    info: EndpointInfo,
}

/// Activate + initialise one endpoint in shared, event-driven mode with the smallest period.
fn open_client(ep: &Endpoint, low_latency: bool, event: &Ev) -> Result<Opened, String> {
    let what = |s: &str, e: windows::core::Error| format!("{} ({}): {s}: {e}", ep.name, if low_latency { "IAudioClient3" } else { "IAudioClient" });
    unsafe {
        let c3: Option<IAudioClient3> = if low_latency { ep.dev.Activate::<IAudioClient3>(CLSCTX_ALL, None).ok() } else { None };
        let mut client: IAudioClient = match &c3 {
            Some(c) => c.cast().map_err(|e| what("cast", e))?,
            None => ep.dev.Activate::<IAudioClient>(CLSCTX_ALL, None).map_err(|e| what("Activate", e))?,
        };
        let mix = MixFormat(client.GetMixFormat().map_err(|e| what("GetMixFormat", e))?);
        let fmt = parse_format(mix.0).map_err(|e| format!("{}: {e}", ep.name))?;
        let mut info = EndpointInfo {
            name: ep.name.clone(),
            id: ep.id.clone(),
            rate: fmt.rate,
            channels: fmt.channels,
            format: fmt.name(),
            ..Default::default()
        };
        let mut initialised = false;
        if let Some(c3) = &c3 {
            let mut p = EnginePeriods::default();
            if c3.GetSharedModeEnginePeriod(mix.0, &mut p.default, &mut p.fundamental, &mut p.min, &mut p.max).is_ok() && p.min > 0 {
                info.periods = Some(p);
                let mut r = c3.InitializeSharedAudioStream(AUDCLNT_STREAMFLAGS_EVENTCALLBACK, p.min, mix.0, None);
                let mut period = p.min;
                if matches!(&r, Err(e) if e.code() == AUDCLNT_E_ENGINE_PERIODICITY_LOCKED) {
                    // Another stream already runs this endpoint at a fixed period: join it.
                    let mut cur_fmt: *mut WAVEFORMATEX = std::ptr::null_mut();
                    let mut cur = 0u32;
                    if c3.GetCurrentSharedModeEnginePeriod(&mut cur_fmt, &mut cur).is_ok() && cur > 0 {
                        let _cur_fmt = MixFormat(cur_fmt);
                        period = cur;
                        r = c3.InitializeSharedAudioStream(AUDCLNT_STREAMFLAGS_EVENTCALLBACK, cur, mix.0, None);
                    }
                }
                if r.is_ok() {
                    initialised = true;
                    info.low_latency = true;
                    info.period_frames = period;
                    let mut cur_fmt: *mut WAVEFORMATEX = std::ptr::null_mut();
                    let mut cur = 0u32;
                    if c3.GetCurrentSharedModeEnginePeriod(&mut cur_fmt, &mut cur).is_ok() {
                        let _cur_fmt = MixFormat(cur_fmt);
                        if cur > 0 {
                            info.period_frames = cur;
                        }
                    }
                } else {
                    // A failed Initialize leaves the client unusable: start over with a fresh one.
                    client = ep.dev.Activate::<IAudioClient>(CLSCTX_ALL, None).map_err(|e| what("re-Activate", e))?;
                }
            }
        }
        if !initialised {
            client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, 0, 0, mix.0, None)
                .map_err(|e| what("Initialize", e))?;
            let (mut def, mut min) = (0i64, 0i64);
            let _ = client.GetDevicePeriod(Some(&mut def), Some(&mut min));
            info.period_frames = ((def.max(1) as f64) * fmt.rate as f64 / 1e7).round() as u32;
        }
        client.SetEventHandle(event.0).map_err(|e| what("SetEventHandle", e))?;
        info.buffer_frames = client.GetBufferSize().map_err(|e| what("GetBufferSize", e))?;
        info.stream_latency_ms = client.GetStreamLatency().map(|hns| hns as f32 / 10_000.0).unwrap_or(0.0);
        Ok(Opened { client, fmt, info })
    }
}

// =============================================================================================
// Audio threads
// =============================================================================================

const SIDE_CAPTURE: u32 = 1;
const SIDE_RENDER: u32 = 2;

/// Per-session control block (audio threads <-> supervisor).
struct Ctl {
    stop: AtomicBool,
    failed_side: AtomicU32,
    hr: AtomicI32,
}

impl Ctl {
    fn fail(&self, side: u32, hr: HRESULT, sh: &Shared) {
        self.hr.store(hr.0, Ordering::Relaxed);
        self.failed_side.store(side, Ordering::Release);
        sh.wake.set();
    }
}

fn timeout_error() -> windows::core::Error {
    windows::core::Error::from_hresult(HRESULT::from_win32(WAIT_TIMEOUT.0))
}

struct CaptureSide {
    client: IAudioClient,
    cap: IAudioCaptureClient,
    event: Arc<Ev>,
    fmt: Fmt,
    prod: Producer,
}
// Safety: COM objects created in the MTA are used from another MTA thread (the capture thread
// joins the MTA before touching them); WASAPI clients are free-threaded.
unsafe impl Send for CaptureSide {}

struct RenderSide {
    client: IAudioClient,
    ren: IAudioRenderClient,
    event: Arc<Ev>,
    fmt: Fmt,
    cons: Consumer,
    target_frames: u32,
    period_frames: u32,
    buffer_frames: u32,
    dsp: Dsp,
}
unsafe impl Send for RenderSide {}

fn capture_thread(mut side: CaptureSide, ctl: Arc<Ctl>, sh: Arc<Shared>) {
    let _com = ComGuard::init_mta();
    let mm = Mmcss::enter();
    if mm.is_some() {
        sh.mmcss_threads.fetch_add(1, Ordering::Relaxed);
    }
    let r = capture_loop(&mut side, &ctl, &sh);
    unsafe {
        let _ = side.client.Stop();
    }
    if let Err(e) = r
        && !ctl.stop.load(Ordering::Acquire) {
            ctl.fail(SIDE_CAPTURE, e.code(), &sh);
        }
}

fn capture_loop(side: &mut CaptureSide, ctl: &Ctl, sh: &Shared) -> windows::core::Result<()> {
    unsafe { side.client.Start()? };
    let rms_window = (side.fmt.rate / 4).max(1) as u64;
    let (mut sumsq, mut nsq, mut peak) = (0f64, 0u64, 0f32);
    let mut idle_ms = 0u32;
    loop {
        let signalled = side.event.wait(100);
        if ctl.stop.load(Ordering::Acquire) {
            return Ok(());
        }
        if !signalled {
            idle_ms += 100;
            if idle_ms >= 3000 {
                return Err(timeout_error());
            }
            continue;
        }
        idle_ms = 0;
        loop {
            if sh.fault.swap(false, Ordering::Relaxed) {
                return Err(windows::core::Error::from_hresult(AUDCLNT_E_DEVICE_INVALIDATED));
            }
            let pkt = unsafe { side.cap.GetNextPacketSize()? };
            if pkt == 0 {
                break;
            }
            let mut data: *mut u8 = std::ptr::null_mut();
            let (mut frames, mut flags) = (0u32, 0u32);
            unsafe { side.cap.GetBuffer(&mut data, &mut frames, &mut flags, None, None)? };
            let n = frames as usize;
            if flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0 {
                sh.glitches.fetch_add(1, Ordering::Relaxed);
            }
            let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null();
            if silent {
                sh.silent_packets.fetch_add(1, Ordering::Relaxed);
            }
            let take = n.min(side.prod.free());
            if take < n {
                sh.overruns.fetch_add(1, Ordering::Relaxed);
                sh.overrun_frames.fetch_add((n - take) as u64, Ordering::Relaxed);
            }
            for i in 0..take {
                let fr = if silent { [0.0; 2] } else { unsafe { read_frame(data, i, &side.fmt) } };
                sumsq += (fr[0] * fr[0] + fr[1] * fr[1]) as f64;
                peak = peak.max(fr[0].abs()).max(fr[1].abs());
                side.prod.write(i, fr);
            }
            side.prod.commit(take);
            sh.last_push_ns.store(crate::core::clock::now_ns(), Ordering::Relaxed);
            unsafe { side.cap.ReleaseBuffer(frames)? };
            nsq += n as u64;
            sh.frames_in.fetch_add(n as u64, Ordering::Relaxed);
            if nsq >= rms_window {
                let ms = sumsq / (2 * nsq) as f64;
                let db = if ms > 1e-12 { 10.0 * ms.log10() } else { -120.0 };
                store_f32(&sh.rms_dbfs, db as f32);
                store_f32(&sh.peak_dbfs, if peak > 1e-6 { 20.0 * peak.log10() } else { -120.0 });
                sumsq = 0.0;
                nsq = 0;
                peak = 0.0;
            }
        }
    }
}

fn render_thread(mut side: RenderSide, ctl: Arc<Ctl>, sh: Arc<Shared>) {
    let _com = ComGuard::init_mta();
    let mm = Mmcss::enter();
    if mm.is_some() {
        sh.mmcss_threads.fetch_add(1, Ordering::Relaxed);
    }
    let r = render_loop(&mut side, &ctl, &sh);
    unsafe {
        let _ = side.client.Stop();
    }
    if let Err(e) = r
        && !ctl.stop.load(Ordering::Acquire) {
            ctl.fail(SIDE_RENDER, e.code(), &sh);
        }
}

fn render_loop(side: &mut RenderSide, ctl: &Ctl, sh: &Shared) -> windows::core::Result<()> {
    unsafe {
        // Pre-roll exactly the fill target with silence, then start.
        let _ = side.ren.GetBuffer(side.target_frames)?;
        side.ren.ReleaseBuffer(side.target_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
        side.client.Start()?;
    }
    let mut idle_ms = 0u32;
    // After every write the buffer holds `target_frames`; if it is found empty later than
    // target + half a period after that write, the engine must have run dry in between.
    let rate = side.fmt.rate.max(1) as f64;
    let late_limit = |target: u32| Duration::from_secs_f64((target as f64 + 0.5 * side.period_frames as f64) / rate);
    let mut late_after = late_limit(side.target_frames);
    let max_target = (side.period_frames.saturating_mul(2)).min(side.buffer_frames).max(side.target_frames);
    let mut last_write = Instant::now();
    loop {
        let signalled = side.event.wait(100);
        if ctl.stop.load(Ordering::Acquire) {
            return Ok(());
        }
        if !signalled {
            idle_ms += 100;
            if idle_ms >= 2000 {
                return Err(timeout_error());
            }
            continue;
        }
        idle_ms = 0;
        let pad = unsafe { side.client.GetCurrentPadding()? };
        let now = Instant::now();
        if pad == 0 && now.duration_since(last_write) > late_after {
            sh.late_writes.fetch_add(1, Ordering::Relaxed);
            if side.target_frames < max_target {
                // The output ran dry once: keep half a period more queued from now on.
                side.target_frames = (side.target_frames + side.period_frames / 2).min(max_target);
                late_after = late_limit(side.target_frames);
                sh.render_target.store(side.target_frames, Ordering::Relaxed);
            }
        }
        let want = side.target_frames.saturating_sub(pad);
        if want == 0 {
            continue;
        }
        let buf = unsafe { side.ren.GetBuffer(want)? };
        if buf.is_null() {
            unsafe { side.ren.ReleaseBuffer(want, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)? };
            continue;
        }
        side.dsp.process(buf, want as usize, &side.fmt, &mut side.cons, sh);
        unsafe { side.ren.ReleaseBuffer(want, 0)? };
        last_write = now;
        sh.frames_out.fetch_add(want as u64, Ordering::Relaxed);
    }
}

// =============================================================================================
// Session + supervisor
// =============================================================================================

struct Session {
    ctl: Arc<Ctl>,
    events: [Arc<Ev>; 2],
    threads: Vec<JoinHandle<()>>,
    out_id: String,
    out_follows_default: bool,
    enumerator: IMMDeviceEnumerator,
}

impl Session {
    fn shutdown(mut self) {
        self.ctl.stop.store(true, Ordering::Release);
        for e in &self.events {
            e.set();
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

fn open_session(sh: &Arc<Shared>, cfg: &AudioCfg, video: &str, tuning: &AudioTuning) -> Result<Session, OpenError> {
    let en = enumerator().map_err(OpenError::Other)?;
    let input = resolve_input(&en, &cfg.input, video)?;
    let (output, follows_default) = resolve_output(&en, &cfg.output)?;
    if !cfg.output.trim().is_empty() && follows_default {
        crate::zlog!("audio: output \"{}\" not found, using the default output \"{}\"", cfg.output, output.name);
    }
    let cap_ev = Arc::new(Ev::new().map_err(OpenError::Other)?);
    let ren_ev = Arc::new(Ev::new().map_err(OpenError::Other)?);
    let cap = open_client(&input, tuning.low_latency, &cap_ev).map_err(OpenError::Other)?;
    let ren = open_client(&output, tuning.low_latency, &ren_ev).map_err(OpenError::Other)?;
    let cap_client: IAudioCaptureClient = unsafe { cap.client.GetService() }.map_err(|e| OpenError::Other(format!("capture service: {e}")))?;
    let ren_client: IAudioRenderClient = unsafe { ren.client.GetService() }.map_err(|e| OpenError::Other(format!("render service: {e}")))?;

    let out_period = ren.info.period_frames.max(1);
    let target_frames =
        ((out_period as f32 * tuning.render_periods).round() as u32).clamp(out_period.min(ren.info.buffer_frames), ren.info.buffer_frames.max(1));
    // Ring: 500 ms max delay + generous headroom.
    let ring = Ring::with_capacity((cap.fmt.rate as usize) * 6 / 5 + 4 * cap.info.period_frames as usize);
    let (prod, cons) = ring.split();
    let vol = load_f32(&sh.volume).clamp(0.0, 1.0);
    let initial_gain = if sh.muted.load(Ordering::Relaxed) { 0.0 } else { vol * vol };
    let dsp = Dsp::new(cap.fmt.rate, ren.fmt.rate, tuning.margin_ms, cap.info.period_frames, initial_gain);

    if let Ok(mut i) = sh.info.lock() {
        i.running = true;
        i.input = cap.info.clone();
        i.output = ren.info.clone();
        i.margin_ms = tuning.margin_ms;
        i.last_error.clear();
    }
    store_f32(&sh.margin_eff_ms, tuning.margin_ms);
    sh.render_target.store(target_frames, Ordering::Relaxed);
    crate::zlog!(
        "audio: in \"{}\" {} Hz {}ch {} period {} (engine {:?}) buffer {} lat {:.1} ms{}",
        cap.info.name,
        cap.info.rate,
        cap.info.channels,
        cap.info.format,
        cap.info.period_frames,
        cap.info.periods,
        cap.info.buffer_frames,
        cap.info.stream_latency_ms,
        if cap.info.low_latency { " [IAudioClient3]" } else { "" }
    );
    crate::zlog!(
        "audio: out \"{}\" {} Hz {}ch {} period {} (engine {:?}) buffer {} fill {} lat {:.1} ms{}; margin {:.1} ms",
        ren.info.name,
        ren.info.rate,
        ren.info.channels,
        ren.info.format,
        ren.info.period_frames,
        ren.info.periods,
        ren.info.buffer_frames,
        target_frames,
        ren.info.stream_latency_ms,
        if ren.info.low_latency { " [IAudioClient3]" } else { "" },
        tuning.margin_ms
    );

    let ctl = Arc::new(Ctl { stop: AtomicBool::new(false), failed_side: AtomicU32::new(0), hr: AtomicI32::new(0) });
    let cap_side = CaptureSide { client: cap.client, cap: cap_client, event: cap_ev.clone(), fmt: cap.fmt, prod };
    let ren_side = RenderSide { client: ren.client, ren: ren_client, event: ren_ev.clone(), fmt: ren.fmt, cons, target_frames, period_frames: out_period, buffer_frames: ren.info.buffer_frames, dsp };
    let mut threads = Vec::new();
    let (c1, s1) = (ctl.clone(), sh.clone());
    match std::thread::Builder::new().name("zero-audio-capture".into()).spawn(move || capture_thread(cap_side, c1, s1)) {
        Ok(t) => threads.push(t),
        Err(e) => return Err(OpenError::Other(format!("capture thread: {e}"))),
    }
    let (c2, s2) = (ctl.clone(), sh.clone());
    match std::thread::Builder::new().name("zero-audio-render".into()).spawn(move || render_thread(ren_side, c2, s2)) {
        Ok(t) => threads.push(t),
        Err(e) => {
            let s = Session { ctl, events: [cap_ev, ren_ev], threads, out_id: String::new(), out_follows_default: false, enumerator: en };
            s.shutdown();
            return Err(OpenError::Other(format!("render thread: {e}")));
        }
    }
    Ok(Session { ctl, events: [cap_ev, ren_ev], threads, out_id: output.id, out_follows_default: follows_default, enumerator: en })
}

/// Blocks until stop, stream failure or a default-output change. Returns (reason, retry_now).
fn run_session(sh: &Shared, s: Session) -> (String, bool) {
    let mut last_default_check = Instant::now();
    loop {
        sh.wake.wait(500);
        if sh.stop.load(Ordering::Acquire) {
            s.shutdown();
            return ("stopped".into(), false);
        }
        let side = s.ctl.failed_side.load(Ordering::Acquire);
        if side != 0 {
            let hr = s.ctl.hr.load(Ordering::Relaxed);
            s.shutdown();
            let which = if side == SIDE_CAPTURE { "input" } else { "output" };
            return (format!("{which} stream stopped: {}", hr_text(hr)), false);
        }
        if s.out_follows_default && last_default_check.elapsed() >= Duration::from_secs(2) {
            last_default_check = Instant::now();
            if let Some(id) = default_output_id(&s.enumerator)
                && id != s.out_id {
                    s.shutdown();
                    return ("default output changed".into(), true);
                }
        }
    }
}

fn supervisor(sh: Arc<Shared>, cfg: AudioCfg, video: String, tuning: AudioTuning, first: mpsc::SyncSender<Result<(), String>>) {
    let _com = ComGuard::init_mta();
    let mut first = Some(first);
    let mut last_logged = String::new();
    while !sh.stop.load(Ordering::Acquire) {
        let mut retry_now = false;
        match open_session(&sh, &cfg, &video, &tuning) {
            Ok(session) => {
                if let Some(tx) = first.take() {
                    let _ = tx.send(Ok(()));
                }
                last_logged.clear();
                let (reason, now) = run_session(&sh, session);
                if let Ok(mut i) = sh.info.lock() {
                    i.running = false;
                    i.last_error = reason.clone();
                }
                if sh.stop.load(Ordering::Acquire) {
                    break;
                }
                sh.restarts.fetch_add(1, Ordering::Relaxed);
                crate::zlog!("audio: {reason}; reopening");
                retry_now = now;
            }
            Err(e) => {
                if let (Some(tx), OpenError::NoInput(msg)) = (first.as_ref(), &e) {
                    let _ = tx.send(Err(msg.clone()));
                    return;
                }
                if let Some(tx) = first.take() {
                    // Endpoint exists but could not be opened yet: start() succeeds, we keep retrying.
                    let _ = tx.send(Ok(()));
                }
                let msg = e.text().to_string();
                if msg != last_logged {
                    crate::zlog!("audio: {msg} (retrying every 2 s)");
                    last_logged = msg.clone();
                }
                if let Ok(mut i) = sh.info.lock() {
                    i.running = false;
                    i.last_error = msg;
                }
            }
        }
        if !retry_now {
            sh.wake.wait(2000);
        }
    }
}

// =============================================================================================
// Public bridge
// =============================================================================================

pub struct AudioBridge {
    shared: Arc<Shared>,
    supervisor: Option<JoinHandle<()>>,
}

impl AudioBridge {
    /// Like `AudioBackend::start` with explicit tuning (used by examples/audio_bridge.rs).
    pub fn start_with(cfg: &AudioCfg, video_device_name: &str, tuning: AudioTuning) -> Result<AudioBridge, String> {
        if !cfg.enabled {
            return Err("audio is disabled in the settings".into());
        }
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            wake: Ev::new()?,
            volume: AtomicU32::new(cfg.volume.clamp(0.0, 1.0).to_bits()),
            muted: AtomicBool::new(cfg.muted),
            delay_ms: AtomicU32::new(cfg.av_offset_ms.clamp(0, 500) as u32),
            underruns: AtomicU64::new(0),
            overruns: AtomicU64::new(0),
            overrun_frames: AtomicU64::new(0),
            glitches: AtomicU64::new(0),
            resyncs: AtomicU64::new(0),
            restarts: AtomicU64::new(0),
            drift_ppm: AtomicU32::new(0),
            drift_est_ppm: AtomicU32::new(0),
            ring_avg_ms: AtomicU32::new(0),
            ring_lat_ms: AtomicU32::new(0),
            margin_eff_ms: AtomicU32::new(0),
            render_target: AtomicU32::new(0),
            last_push_ns: AtomicU64::new(0),
            ring_min_ms: AtomicU32::new(0),
            rms_dbfs: AtomicU32::new((-120.0f32).to_bits()),
            frames_in: AtomicU64::new(0),
            frames_out: AtomicU64::new(0),
            late_writes: AtomicU64::new(0),
            silent_packets: AtomicU64::new(0),
            peak_dbfs: AtomicU32::new((-120.0f32).to_bits()),
            mmcss_threads: AtomicU32::new(0),
            fault: AtomicBool::new(false),
            info: Mutex::new(Info::default()),
        });
        let (tx, rx) = mpsc::sync_channel(1);
        let (sh, c, v) = (shared.clone(), cfg.clone(), video_device_name.to_string());
        let th = std::thread::Builder::new()
            .name("zero-audio".into())
            .spawn(move || supervisor(sh, c, v, tuning, tx))
            .map_err(|e| format!("audio thread: {e}"))?;
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Err(e)) => {
                let _ = th.join();
                Err(e)
            }
            // Ok, or still opening after 5 s (keeps trying in the background).
            _ => Ok(AudioBridge { shared, supervisor: Some(th) }),
        }
    }

    /// Test hook: make the running input stream fail with AUDCLNT_E_DEVICE_INVALIDATED, exactly
    /// like an unplug, to exercise the stop / retry-every-2-s path.
    #[doc(hidden)]
    pub fn simulate_device_loss(&self) {
        self.shared.fault.store(true, Ordering::Relaxed);
    }

    /// Live counters and the negotiated endpoint parameters.
    pub fn stats(&self) -> AudioStats {
        let sh = &self.shared;
        let (running, input, output, margin_ms, last_error) = match sh.info.lock() {
            Ok(i) => (i.running, i.input.clone(), i.output.clone(), i.margin_ms, i.last_error.clone()),
            Err(_) => Default::default(),
        };
        AudioStats {
            running,
            input,
            output,
            render_target_frames: sh.render_target.load(Ordering::Relaxed),
            margin_ms,
            effective_margin_ms: load_f32(&sh.margin_eff_ms),
            delay_ms: sh.delay_ms.load(Ordering::Relaxed),
            underruns: sh.underruns.load(Ordering::Relaxed),
            overruns: sh.overruns.load(Ordering::Relaxed),
            overrun_frames: sh.overrun_frames.load(Ordering::Relaxed),
            capture_glitches: sh.glitches.load(Ordering::Relaxed),
            resyncs: sh.resyncs.load(Ordering::Relaxed),
            restarts: sh.restarts.load(Ordering::Relaxed),
            drift_ppm: load_f32(&sh.drift_ppm),
            drift_estimate_ppm: load_f32(&sh.drift_est_ppm),
            ring_avg_ms: load_f32(&sh.ring_avg_ms),
            ring_latency_ms: load_f32(&sh.ring_lat_ms),
            ring_min_ms: load_f32(&sh.ring_min_ms),
            input_rms_dbfs: load_f32(&sh.rms_dbfs),
            frames_in: sh.frames_in.load(Ordering::Relaxed),
            frames_out: sh.frames_out.load(Ordering::Relaxed),
            output_late_writes: sh.late_writes.load(Ordering::Relaxed),
            silent_packets: sh.silent_packets.load(Ordering::Relaxed),
            input_peak_dbfs: load_f32(&sh.peak_dbfs),
            mmcss: sh.mmcss_threads.load(Ordering::Relaxed) >= 2,
            last_error,
        }
    }
}

impl AudioBackend for AudioBridge {
    fn list_inputs() -> Vec<AudioDevice> {
        list(eCapture)
    }
    fn list_outputs() -> Vec<AudioDevice> {
        list(eRender)
    }
    fn start(cfg: &AudioCfg, video_device_name: &str) -> Result<Self, String> {
        AudioBridge::start_with(cfg, video_device_name, AudioTuning::from_env())
    }
    /// 0.0..1.0, applied with a squared taper (perceptually even) and a 10 ms ramp.
    fn set_volume(&self, v: f32) {
        store_f32(&self.shared.volume, if v.is_finite() { v.clamp(0.0, 1.0) } else { 1.0 });
    }
    fn set_muted(&self, muted: bool) {
        self.shared.muted.store(muted, Ordering::Relaxed);
    }
    /// 0..500 ms. Small changes glide (resample trim), large ones fade-skip/insert.
    fn set_delay_ms(&self, ms: u32) {
        self.shared.delay_ms.store(ms.min(500), Ordering::Relaxed);
    }
    fn latency_info(&self) -> String {
        let s = self.stats();
        if !s.running {
            return if s.last_error.is_empty() { "audio: starting".into() } else { format!("audio: reconnecting ({})", s.last_error) };
        }
        let out_ms = if s.output.rate == 0 { 0.0 } else { s.render_target_frames as f32 * 1000.0 / s.output.rate as f32 };
        let ring = (s.ring_latency_ms - s.delay_ms as f32).max(0.0);
        let mut t = format!(
            "audio in {:.1} ms + ring {:.1} ms + delay {} ms + out {:.1} ms (in {}f@{}k{}, out {}f x{:.0}, buf {}f{})",
            s.input.period_ms(),
            ring,
            s.delay_ms,
            out_ms,
            s.input.period_frames,
            s.input.rate / 1000,
            if s.input.low_latency { " LL" } else { "" },
            s.output.period_frames,
            s.render_target_frames as f32 / s.output.period_frames.max(1) as f32,
            s.output.buffer_frames,
            if s.output.low_latency { " LL" } else { "" },
        );
        if s.underruns > 0 {
            t.push_str(&format!(", {} underruns", s.underruns));
        }
        t
    }
    fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.wake.set();
        if let Some(t) = self.supervisor.take() {
            let _ = t.join();
        }
        if let Ok(mut i) = self.shared.info.lock() {
            i.running = false;
        }
    }
}

impl Drop for AudioBridge {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh() -> Shared {
        Shared {
            stop: AtomicBool::new(false),
            wake: Ev::new().unwrap(),
            volume: AtomicU32::new(1.0f32.to_bits()),
            muted: AtomicBool::new(false),
            delay_ms: AtomicU32::new(0),
            underruns: AtomicU64::new(0),
            overruns: AtomicU64::new(0),
            overrun_frames: AtomicU64::new(0),
            glitches: AtomicU64::new(0),
            resyncs: AtomicU64::new(0),
            restarts: AtomicU64::new(0),
            drift_ppm: AtomicU32::new(0),
            drift_est_ppm: AtomicU32::new(0),
            ring_avg_ms: AtomicU32::new(0),
            ring_lat_ms: AtomicU32::new(0),
            margin_eff_ms: AtomicU32::new(0),
            render_target: AtomicU32::new(0),
            last_push_ns: AtomicU64::new(0),
            ring_min_ms: AtomicU32::new(0),
            rms_dbfs: AtomicU32::new(0),
            frames_in: AtomicU64::new(0),
            frames_out: AtomicU64::new(0),
            late_writes: AtomicU64::new(0),
            silent_packets: AtomicU64::new(0),
            peak_dbfs: AtomicU32::new((-120.0f32).to_bits()),
            mmcss_threads: AtomicU32::new(0),
            fault: AtomicBool::new(false),
            info: Mutex::new(Info::default()),
        }
    }

    const F32_STEREO: Fmt = Fmt { rate: 48000, channels: 2, block_align: 8, bytes_per_sample: 4, sample: SampleFmt::F32 };

    #[test]
    fn ring_wraps_and_counts() {
        let ring = Ring::with_capacity(1000);
        let (mut p, mut c) = ring.split();
        assert_eq!(p.free(), 1024);
        for round in 0..5 {
            for i in 0..700 {
                p.write(i, [i as f32, round as f32]);
            }
            p.commit(700);
            assert_eq!(c.available(), 700);
            for i in 0..700 {
                assert_eq!(c.pop(), Some([i as f32, round as f32]));
            }
            assert_eq!(c.pop(), None);
            c.publish();
        }
    }

    #[test]
    fn sample_conversions_roundtrip() {
        let mut b = [0u8; 4];
        for s in [SampleFmt::F32, SampleFmt::I16, SampleFmt::I24, SampleFmt::I32] {
            for v in [-1.0f32, -0.5, 0.0, 0.25, 0.999] {
                unsafe {
                    write_sample(b.as_mut_ptr(), s, v);
                    let back = read_sample(b.as_ptr(), s);
                    assert!((back - v).abs() < 1e-4, "{s:?} {v} -> {back}");
                }
            }
        }
    }

    /// Simulates a 10 ms capture packet cadence against a 128-frame render cadence with a
    /// slightly fast capture clock: the DSP must converge without underruns and settle the
    /// drift trim near the true ratio.
    #[test]
    fn dsp_tracks_drift_without_underruns() {
        let sh = sh();
        let ring = Ring::with_capacity(65536);
        let (mut p, mut c) = ring.split();
        let mut dsp = Dsp::new(48000, 48000, 1.0, 480, 1.0);
        let mut out = vec![0u8; 128 * 8];
        let drift = 1.0 + 150e-6; // capture clock 150 ppm fast
        let mut cap_acc = 0.0f64;
        let mut phase = 0.0f64;
        // 60 s of simulated time in render-period steps.
        let steps = (60.0 * 48000.0 / 128.0) as usize;
        for _ in 0..steps {
            cap_acc += 128.0 * drift;
            while cap_acc >= 480.0 {
                cap_acc -= 480.0;
                for i in 0..480 {
                    phase += 2.0 * std::f64::consts::PI * 1000.0 / 48000.0;
                    p.write(i, [phase.sin() as f32 * 0.5, 0.0]);
                }
                p.commit(480);
            }
            dsp.process(out.as_mut_ptr(), 128, &F32_STEREO, &mut c, &sh);
        }
        let under = sh.underruns.load(Ordering::Relaxed);
        let est = load_f32(&sh.drift_est_ppm);
        let min_ms = load_f32(&sh.ring_min_ms);
        assert_eq!(under, 0, "underruns");
        assert!((est - 150.0).abs() < 60.0, "drift estimate {est} ppm");
        assert!((min_ms - 1.0).abs() < 1.0, "low-water mark {min_ms} ms");
    }

    #[test]
    fn dsp_delay_change_resyncs_once() {
        let sh = sh();
        let ring = Ring::with_capacity(65536);
        let (mut p, mut c) = ring.split();
        let mut dsp = Dsp::new(48000, 48000, 1.0, 480, 1.0);
        let mut out = vec![0u8; 128 * 8];
        let mut cap_acc = 0.0f64;
        let mut run = |secs: f64, dsp: &mut Dsp| {
            for _ in 0..(secs * 48000.0 / 128.0) as usize {
                cap_acc += 128.0;
                while cap_acc >= 480.0 {
                    cap_acc -= 480.0;
                    for i in 0..480 {
                        p.write(i, [0.1, 0.1]);
                    }
                    p.commit(480);
                }
                dsp.process(out.as_mut_ptr(), 128, &F32_STEREO, &mut c, &sh);
            }
        };
        run(5.0, &mut dsp);
        sh.delay_ms.store(100, Ordering::Relaxed);
        run(5.0, &mut dsp);
        let avg_up = load_f32(&sh.ring_avg_ms);
        sh.delay_ms.store(0, Ordering::Relaxed);
        run(5.0, &mut dsp);
        let avg_down = load_f32(&sh.ring_avg_ms);
        assert_eq!(sh.resyncs.load(Ordering::Relaxed), 2);
        assert!(avg_up > 100.0 && avg_up < 112.0, "avg with 100 ms delay: {avg_up}");
        assert!(avg_down < 12.0, "avg back at 0 ms: {avg_down}");
        // A deliberate re-prime after the delay increase is not an underrun.
        assert_eq!(sh.underruns.load(Ordering::Relaxed), 0);
    }

    /// Worst case for a small margin: capture and render both run 480-frame / 10 ms periods
    /// and a capture packet normally lands 1 ms before the render pass, but 1 % of packets come
    /// 2 ms late (after the pass that needed them). The bridge may glitch a few times while it
    /// learns the margin (at most two 5 ms steps), then must stay clean.
    #[test]
    fn dsp_learns_margin_under_phase_jitter() {
        let sh = sh();
        let ring = Ring::with_capacity(65536);
        let (mut p, mut c) = ring.split();
        let mut dsp = Dsp::new(48000, 48000, 1.0, 480, 1.0);
        let mut out = vec![0u8; 480 * 8];
        let mut rng = 0x2545_F491u32;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            rng as f32 / u32::MAX as f32
        };
        let cycles = 60_000; // 10 min
        let mut under_half = 0;
        for k in 0..cycles {
            let late = next() < 0.01;
            let push = |p: &mut Producer| {
                for i in 0..480 {
                    p.write(i, [0.1, -0.1]);
                }
                p.commit(480);
            };
            if late {
                dsp.process(out.as_mut_ptr(), 480, &F32_STEREO, &mut c, &sh);
                push(&mut p);
            } else {
                push(&mut p);
                dsp.process(out.as_mut_ptr(), 480, &F32_STEREO, &mut c, &sh);
            }
            if k == cycles / 2 {
                under_half = sh.underruns.load(Ordering::Relaxed);
            }
        }
        let total = sh.underruns.load(Ordering::Relaxed);
        let eff = load_f32(&sh.margin_eff_ms);
        assert!(total <= 3, "underruns {total}");
        assert_eq!(total, under_half, "underruns in the last 5 minutes (margin {eff} ms)");
        // Learned margin stays bounded (<= 1 ms + two capture packets).
        assert!(eff <= 21.0, "margin {eff} ms");
    }
}
