//! CoreAudio bridge: capture card input -> output device.
//!
//! Two AUHAL units: one input unit on the card's audio device (callback pulls the samples
//! with AudioUnitRender) and one output unit (default output or a chosen device) whose render
//! callback reads from a lock-free SPSC ring. Both devices get the smallest stable IO buffer
//! (128 frames, clamped to the device's range). The ring keeps a small target fill
//! (input buffer + output buffer + safety + the user's A/V delay). The two clocks drift, so
//! the output callback consumes one frame more/less per callback when the fill leaves a
//! small dead band (inaudible linear resample) and jumps when far off (delay change, stall).
//! Nothing in the callbacks allocates, locks or logs.
use crate::core::config::AudioCfg;
use crate::core::ui_model::AudioDevice;
use crate::platform::AudioBackend;
use objc2_audio_toolbox::{
    AURenderCallbackStruct, AudioComponentDescription, AudioComponentFindNext, AudioComponentInstanceDispose, AudioComponentInstanceNew,
    AudioOutputUnitStart, AudioOutputUnitStop, AudioUnit, AudioUnitInitialize, AudioUnitRender, AudioUnitRenderActionFlags, AudioUnitSetProperty,
    AudioUnitUninitialize, kAudioOutputUnitProperty_CurrentDevice, kAudioOutputUnitProperty_EnableIO, kAudioOutputUnitProperty_SetInputCallback,
    kAudioUnitManufacturer_Apple, kAudioUnitProperty_SetRenderCallback, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Global,
    kAudioUnitScope_Input, kAudioUnitScope_Output, kAudioUnitSubType_DefaultOutput, kAudioUnitSubType_HALOutput, kAudioUnitType_Output,
};
use objc2_core_audio::{
    AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize, AudioObjectPropertyAddress, AudioObjectSetPropertyData,
    kAudioDevicePropertyBufferFrameSize, kAudioDevicePropertyBufferFrameSizeRange, kAudioDevicePropertyDeviceUID, kAudioDevicePropertyLatency,
    kAudioDevicePropertyNominalSampleRate, kAudioDevicePropertySafetyOffset, kAudioDevicePropertyStreamConfiguration,
    kAudioHardwarePropertyDefaultOutputDevice, kAudioHardwarePropertyDevices, kAudioObjectPropertyElementMain, kAudioObjectPropertyName,
    kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyScopeInput, kAudioObjectPropertyScopeOutput, kAudioObjectSystemObject,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, AudioTimeStamp, AudioValueRange, kAudioFormatFlagIsFloat, kAudioFormatFlagIsPacked,
    kAudioFormatLinearPCM,
};
use objc2_core_foundation::{CFRetained, CFString};
use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

type OSStatus = i32;
const SYSTEM: u32 = kAudioObjectSystemObject as u32;
const TARGET_IO_FRAMES: u32 = 128;
const RING_FRAMES: usize = 1 << 16; // ~1.4 s at 48 kHz (also bounds the A/V delay)
const SCRATCH_FRAMES: usize = 8192;

// ---------------------------------------------------------------------------------------------
// HAL helpers

fn addr(sel: u32, scope: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress { mSelector: sel, mScope: scope, mElement: kAudioObjectPropertyElementMain }
}

fn get_prop<T: Copy>(obj: u32, sel: u32, scope: u32, init: T) -> Option<T> {
    let mut a = addr(sel, scope);
    let mut v = init;
    let mut size = std::mem::size_of::<T>() as u32;
    // SAFETY: `v` is a valid buffer of `size` bytes.
    let st = unsafe {
        AudioObjectGetPropertyData(obj, NonNull::from(&mut a), 0, std::ptr::null(), NonNull::from(&mut size), NonNull::from(&mut v).cast())
    };
    if st == 0 { Some(v) } else { None }
}

fn set_prop<T: Copy>(obj: u32, sel: u32, scope: u32, v: T) -> bool {
    let mut a = addr(sel, scope);
    let mut v = v;
    // SAFETY: `v` is a valid buffer of the stated size.
    unsafe {
        AudioObjectSetPropertyData(obj, NonNull::from(&mut a), 0, std::ptr::null(), std::mem::size_of::<T>() as u32, NonNull::from(&mut v).cast())
            == 0
    }
}

fn get_string(obj: u32, sel: u32) -> String {
    let p: *const CFString = std::ptr::null();
    match get_prop(obj, sel, kAudioObjectPropertyScopeGlobal, p) {
        Some(p) if !p.is_null() => {
            // SAFETY: Copy rule: the HAL returns a +1 CFString.
            let s = unsafe { CFRetained::from_raw(NonNull::new_unchecked(p as *mut CFString)) };
            s.to_string()
        }
        _ => String::new(),
    }
}

fn all_device_ids() -> Vec<u32> {
    let mut a = addr(kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal);
    let mut size = 0u32;
    // SAFETY: size query.
    if unsafe { AudioObjectGetPropertyDataSize(SYSTEM, NonNull::from(&mut a), 0, std::ptr::null(), NonNull::from(&mut size)) } != 0 {
        return Vec::new();
    }
    let n = size as usize / 4;
    let mut ids = vec![0u32; n];
    if n == 0 {
        return ids;
    }
    // SAFETY: `ids` holds `size` bytes.
    let st = unsafe {
        AudioObjectGetPropertyData(
            SYSTEM,
            NonNull::from(&mut a),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::new_unchecked(ids.as_mut_ptr().cast()),
        )
    };
    if st != 0 {
        return Vec::new();
    }
    ids.truncate(size as usize / 4);
    ids
}

fn channel_count(id: u32, scope: u32) -> u32 {
    let mut a = addr(kAudioDevicePropertyStreamConfiguration, scope);
    let mut size = 0u32;
    // SAFETY: size query.
    if unsafe { AudioObjectGetPropertyDataSize(id, NonNull::from(&mut a), 0, std::ptr::null(), NonNull::from(&mut size)) } != 0 || size == 0 {
        return 0;
    }
    // u64 storage keeps the AudioBufferList suitably aligned.
    let mut buf = vec![0u64; (size as usize).div_ceil(8)];
    // SAFETY: buffer holds at least `size` bytes.
    let st = unsafe {
        AudioObjectGetPropertyData(
            id,
            NonNull::from(&mut a),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::new_unchecked(buf.as_mut_ptr().cast()),
        )
    };
    if st != 0 {
        return 0;
    }
    let list = buf.as_ptr() as *const AudioBufferList;
    // SAFETY: the HAL filled a variable-length AudioBufferList.
    unsafe {
        let n = (*list).mNumberBuffers as usize;
        let first = std::ptr::addr_of!((*list).mBuffers) as *const AudioBuffer;
        (0..n).map(|i| (*first.add(i)).mNumberChannels).sum()
    }
}

struct Dev {
    id: u32,
    name: String,
    uid: String,
}

fn devices(scope: u32) -> Vec<Dev> {
    all_device_ids()
        .into_iter()
        .filter(|&id| channel_count(id, scope) > 0)
        .map(|id| Dev { id, name: get_string(id, kAudioObjectPropertyName), uid: get_string(id, kAudioDevicePropertyDeviceUID) })
        .collect()
}

/// The capture card's own audio input: name match with the video device, then common
/// capture-card names. Never falls back to an arbitrary input (that could be a microphone
/// feeding the speakers).
fn auto_pick<'a>(inputs: &'a [Dev], video: &str) -> Option<&'a Dev> {
    let v = video.to_lowercase();
    if !v.is_empty() {
        if let Some(d) = inputs.iter().find(|d| {
            let n = d.name.to_lowercase();
            n.contains(&v) || v.contains(&n)
        }) {
            return Some(d);
        }
        if let Some(word) = v.split(|c: char| !c.is_alphanumeric()).find(|w| w.len() >= 3)
            && let Some(d) = inputs.iter().find(|d| d.name.to_lowercase().contains(word))
        {
            return Some(d);
        }
    }
    const HINTS: [&str; 7] = ["capture", "hdmi", "cam link", "elgato", "usb video", "uvc", "ugreen"];
    inputs.iter().find(|d| {
        let n = d.name.to_lowercase();
        HINTS.iter().any(|h| n.contains(h))
    })
}

fn set_small_buffer(id: u32, scope: u32) -> u32 {
    let range = get_prop(id, kAudioDevicePropertyBufferFrameSizeRange, scope, AudioValueRange { mMinimum: 0.0, mMaximum: 0.0 });
    let want = match range {
        Some(r) if r.mMaximum > 0.0 => (TARGET_IO_FRAMES as f64).clamp(r.mMinimum, r.mMaximum) as u32,
        _ => TARGET_IO_FRAMES,
    };
    set_prop(id, kAudioDevicePropertyBufferFrameSize, scope, want);
    get_prop(id, kAudioDevicePropertyBufferFrameSize, scope, want).unwrap_or(want)
}

fn device_latency_frames(id: u32, scope: u32) -> u32 {
    get_prop(id, kAudioDevicePropertyLatency, scope, 0u32).unwrap_or(0) + get_prop(id, kAudioDevicePropertySafetyOffset, scope, 0u32).unwrap_or(0)
}

// ---------------------------------------------------------------------------------------------
// Ring + shared state

struct Shared {
    buf: Box<[UnsafeCell<f32>]>,
    write: AtomicUsize,
    read: AtomicUsize,
    volume_bits: AtomicU32,
    muted: AtomicBool,
    delay_frames: AtomicU32,
    base_target: u32,
    in_channels: u32,
    input_unit: AudioUnit,
    /// Input-callback-only scratch buffer (interleaved, allocated up front).
    scratch: UnsafeCell<Box<[f32]>>,
    /// Output-callback-only "pre-rolled" flag.
    primed: UnsafeCell<bool>,
    underruns: AtomicU64,
    overflows: AtomicU64,
    last_fill: AtomicU32,
}
// SAFETY: SPSC discipline: `scratch` is only touched by the input callback, `primed` only by
// the output callback; ring slots are handed over through the release/acquire indices.
unsafe impl Sync for Shared {}
unsafe impl Send for Shared {}

impl Shared {
    #[inline]
    fn slot(&self, frame: usize, ch: usize) -> *mut f32 {
        self.buf[((frame & (RING_FRAMES - 1)) << 1) | ch].get()
    }
    fn target(&self) -> usize {
        (self.base_target + self.delay_frames.load(Ordering::Relaxed)) as usize
    }
}

unsafe extern "C-unwind" fn input_cb(
    refcon: NonNull<c_void>,
    flags: NonNull<AudioUnitRenderActionFlags>,
    ts: NonNull<AudioTimeStamp>,
    bus: u32,
    frames: u32,
    _data: *mut AudioBufferList,
) -> OSStatus {
    // SAFETY: refcon is the Box<Shared> pointer, alive while the units exist.
    let sh = unsafe { &*(refcon.as_ptr() as *const Shared) };
    let n = frames as usize;
    let ch = sh.in_channels.clamp(1, 2) as usize;
    // SAFETY: only this callback touches the scratch buffer.
    let scratch = unsafe { &mut *sh.scratch.get() };
    if n * ch > scratch.len() {
        return 0;
    }
    let mut abl = AudioBufferList {
        mNumberBuffers: 1,
        mBuffers: [AudioBuffer { mNumberChannels: ch as u32, mDataByteSize: (n * ch * 4) as u32, mData: scratch.as_mut_ptr().cast() }],
    };
    // SAFETY: valid unit and buffer list for `frames` frames.
    let st = unsafe { AudioUnitRender(sh.input_unit, flags.as_ptr(), ts, bus, frames, NonNull::from(&mut abl)) };
    if st != 0 {
        return st;
    }
    let w = sh.write.load(Ordering::Relaxed);
    let r = sh.read.load(Ordering::Acquire);
    if w - r + n > RING_FRAMES {
        sh.overflows.fetch_add(1, Ordering::Relaxed);
        return 0;
    }
    for i in 0..n {
        let (l, rr) = if ch == 1 { (scratch[i], scratch[i]) } else { (scratch[i * 2], scratch[i * 2 + 1]) };
        // SAFETY: slots between write and read+RING_FRAMES belong to the producer.
        unsafe {
            *sh.slot(w + i, 0) = l;
            *sh.slot(w + i, 1) = rr;
        }
    }
    sh.write.store(w + n, Ordering::Release);
    0
}

unsafe extern "C-unwind" fn output_cb(
    refcon: NonNull<c_void>,
    _flags: NonNull<AudioUnitRenderActionFlags>,
    _ts: NonNull<AudioTimeStamp>,
    _bus: u32,
    frames: u32,
    data: *mut AudioBufferList,
) -> OSStatus {
    // SAFETY: refcon is the Box<Shared> pointer.
    let sh = unsafe { &*(refcon.as_ptr() as *const Shared) };
    if data.is_null() {
        return 0;
    }
    let n = frames as usize;
    // SAFETY: the output unit gives one interleaved stereo float buffer of `frames` frames.
    let out = unsafe {
        let b = &mut (*data).mBuffers[0];
        if b.mData.is_null() || (b.mDataByteSize as usize) < n * 8 {
            return 0;
        }
        std::slice::from_raw_parts_mut(b.mData as *mut f32, n * 2)
    };
    // SAFETY: only this callback touches `primed`.
    let primed = unsafe { &mut *sh.primed.get() };
    let w = sh.write.load(Ordering::Acquire);
    let mut r = sh.read.load(Ordering::Relaxed);
    let target = sh.target();
    let mut avail = w - r;
    sh.last_fill.store(avail as u32, Ordering::Relaxed);
    if !*primed {
        if avail >= target.max(n) {
            *primed = true;
        } else {
            out.fill(0.0);
            return 0;
        }
    }
    // Far too much buffered (delay lowered, input burst): jump back to the target.
    let jump = target + n * 4 + 1024;
    if avail > jump {
        r = w - target;
        avail = target;
    }
    let slack = sh.base_target as usize / 2 + 16;
    let consume = if avail > target + slack && n > 8 {
        n + 1
    } else if avail + 16 < target && n > 8 && avail > n {
        n - 1
    } else {
        n
    };
    if avail < consume {
        sh.underruns.fetch_add(1, Ordering::Relaxed);
        *primed = false;
        out.fill(0.0);
        sh.read.store(r, Ordering::Release);
        return 0;
    }
    let gain = if sh.muted.load(Ordering::Relaxed) { 0.0 } else { f32::from_bits(sh.volume_bits.load(Ordering::Relaxed)) };
    // SAFETY: slots [r, r + consume) were published by the producer.
    unsafe {
        if consume == n {
            for i in 0..n {
                out[i * 2] = *sh.slot(r + i, 0) * gain;
                out[i * 2 + 1] = *sh.slot(r + i, 1) * gain;
            }
        } else {
            let step = (consume - 1) as f32 / (n - 1).max(1) as f32;
            for i in 0..n {
                let pos = i as f32 * step;
                let i0 = pos as usize;
                let i1 = (i0 + 1).min(consume - 1);
                let f = pos - i0 as f32;
                for c in 0..2 {
                    let a = *sh.slot(r + i0, c);
                    let b = *sh.slot(r + i1, c);
                    out[i * 2 + c] = (a + (b - a) * f) * gain;
                }
            }
        }
    }
    sh.read.store(r + consume, Ordering::Release);
    0
}

// ---------------------------------------------------------------------------------------------

fn float_format(rate: f64, channels: u32) -> AudioStreamBasicDescription {
    AudioStreamBasicDescription {
        mSampleRate: rate,
        mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
        mBytesPerPacket: 4 * channels,
        mFramesPerPacket: 1,
        mBytesPerFrame: 4 * channels,
        mChannelsPerFrame: channels,
        mBitsPerChannel: 32,
        mReserved: 0,
    }
}

fn new_unit(sub: u32) -> Result<AudioUnit, String> {
    let mut desc = AudioComponentDescription {
        componentType: kAudioUnitType_Output,
        componentSubType: sub,
        componentManufacturer: kAudioUnitManufacturer_Apple,
        componentFlags: 0,
        componentFlagsMask: 0,
    };
    // SAFETY: standard component lookup.
    let comp = unsafe { AudioComponentFindNext(std::ptr::null_mut(), NonNull::from(&mut desc)) };
    if comp.is_null() {
        return Err("audio output component not found".into());
    }
    let mut unit: AudioUnit = std::ptr::null_mut();
    // SAFETY: out pointer to a local.
    let st = unsafe { AudioComponentInstanceNew(comp, NonNull::from(&mut unit)) };
    if st != 0 || unit.is_null() { Err(format!("AudioComponentInstanceNew failed ({st})")) } else { Ok(unit) }
}

fn unit_set<T>(unit: AudioUnit, id: u32, scope: u32, elem: u32, v: &T) -> Result<(), String> {
    // SAFETY: `v` is a valid buffer of the stated size.
    let st = unsafe { AudioUnitSetProperty(unit, id, scope, elem, (v as *const T).cast(), std::mem::size_of::<T>() as u32) };
    if st == 0 { Ok(()) } else { Err(format!("AudioUnitSetProperty({id}) failed ({st})")) }
}

fn dispose(unit: AudioUnit) {
    if !unit.is_null() {
        // SAFETY: unit created by AudioComponentInstanceNew.
        unsafe {
            AudioOutputUnitStop(unit);
            AudioUnitUninitialize(unit);
            AudioComponentInstanceDispose(unit);
        }
    }
}

pub struct AudioBridge {
    shared: *mut Shared,
    input: AudioUnit,
    output: AudioUnit,
    rate: f64,
    in_frames: u32,
    out_frames: u32,
    dev_latency_frames: u32,
    in_name: String,
    out_name: String,
}

impl AudioBridge {
    fn shared(&self) -> Option<&Shared> {
        // SAFETY: valid until stop() nulls it.
        unsafe { self.shared.as_ref() }
    }
}

impl AudioBackend for AudioBridge {
    fn list_inputs() -> Vec<AudioDevice> {
        devices(kAudioObjectPropertyScopeInput).into_iter().map(|d| AudioDevice { name: d.name, id: d.uid }).collect()
    }

    fn list_outputs() -> Vec<AudioDevice> {
        devices(kAudioObjectPropertyScopeOutput).into_iter().map(|d| AudioDevice { name: d.name, id: d.uid }).collect()
    }

    fn start(cfg: &AudioCfg, video_device_name: &str) -> Result<Self, String> {
        if !cfg.enabled {
            return Err("audio disabled".into());
        }
        let inputs = devices(kAudioObjectPropertyScopeInput);
        let input = if cfg.input.is_empty() {
            auto_pick(&inputs, video_device_name).ok_or("capture card audio input not found (pick one in Settings)")?
        } else {
            inputs.iter().find(|d| d.name == cfg.input).ok_or_else(|| format!("audio input {:?} not found", cfg.input))?
        };
        let outputs = devices(kAudioObjectPropertyScopeOutput);
        let output = if cfg.output.is_empty() {
            None
        } else {
            Some(outputs.iter().find(|d| d.name == cfg.output).ok_or_else(|| format!("audio output {:?} not found", cfg.output))?)
        };
        let out_id = match output {
            Some(o) => o.id,
            None => get_prop(SYSTEM, kAudioHardwarePropertyDefaultOutputDevice, kAudioObjectPropertyScopeGlobal, 0u32).unwrap_or(0),
        };
        let rate =
            get_prop(input.id, kAudioDevicePropertyNominalSampleRate, kAudioObjectPropertyScopeGlobal, 0f64).filter(|r| *r > 0.0).unwrap_or(48_000.0);
        let in_ch = channel_count(input.id, kAudioObjectPropertyScopeInput).clamp(1, 2);
        let in_frames = set_small_buffer(input.id, kAudioObjectPropertyScopeInput);
        let out_frames = if out_id != 0 { set_small_buffer(out_id, kAudioObjectPropertyScopeOutput) } else { 512 };
        let dev_latency_frames = device_latency_frames(input.id, kAudioObjectPropertyScopeInput)
            + if out_id != 0 { device_latency_frames(out_id, kAudioObjectPropertyScopeOutput) } else { 0 };

        let input_unit = new_unit(kAudioUnitSubType_HALOutput)?;
        let base_target = in_frames + out_frames + 64;
        let delay = (cfg.av_offset_ms.clamp(0, 500) as f64 * rate / 1000.0) as u32;
        let shared = Box::into_raw(Box::new(Shared {
            buf: (0..RING_FRAMES * 2).map(|_| UnsafeCell::new(0.0)).collect(),
            write: AtomicUsize::new(0),
            read: AtomicUsize::new(0),
            volume_bits: AtomicU32::new(cfg.volume.clamp(0.0, 1.0).to_bits()),
            muted: AtomicBool::new(cfg.muted),
            delay_frames: AtomicU32::new(delay.min(RING_FRAMES as u32 / 2)),
            base_target,
            in_channels: in_ch,
            input_unit,
            scratch: UnsafeCell::new(vec![0.0f32; SCRATCH_FRAMES * 2].into_boxed_slice()),
            primed: UnsafeCell::new(false),
            underruns: AtomicU64::new(0),
            overflows: AtomicU64::new(0),
            last_fill: AtomicU32::new(0),
        }));
        let refcon = shared as *mut c_void;
        let mut bridge = AudioBridge {
            shared,
            input: input_unit,
            output: std::ptr::null_mut(),
            rate,
            in_frames,
            out_frames,
            dev_latency_frames,
            in_name: input.name.clone(),
            out_name: output.map(|o| o.name.clone()).unwrap_or_else(|| "System default".into()),
        };

        let setup = (|| -> Result<(), String> {
            // Input AUHAL: enable input (element 1), disable output (element 0).
            unit_set(input_unit, kAudioOutputUnitProperty_EnableIO, kAudioUnitScope_Input, 1, &1u32)?;
            unit_set(input_unit, kAudioOutputUnitProperty_EnableIO, kAudioUnitScope_Output, 0, &0u32)?;
            unit_set(input_unit, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global, 0, &input.id)?;
            unit_set(input_unit, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Output, 1, &float_format(rate, in_ch))?;
            let cb = AURenderCallbackStruct { inputProc: Some(input_cb), inputProcRefCon: refcon };
            unit_set(input_unit, kAudioOutputUnitProperty_SetInputCallback, kAudioUnitScope_Global, 0, &cb)?;
            // SAFETY: configured unit.
            let st = unsafe { AudioUnitInitialize(input_unit) };
            if st != 0 {
                return Err(format!("input AudioUnitInitialize failed ({st})"));
            }

            let out_unit = new_unit(if output.is_some() { kAudioUnitSubType_HALOutput } else { kAudioUnitSubType_DefaultOutput })?;
            bridge.output = out_unit;
            if let Some(o) = output {
                unit_set(out_unit, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global, 0, &o.id)?;
            }
            unit_set(out_unit, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Input, 0, &float_format(rate, 2))?;
            let cb = AURenderCallbackStruct { inputProc: Some(output_cb), inputProcRefCon: refcon };
            unit_set(out_unit, kAudioUnitProperty_SetRenderCallback, kAudioUnitScope_Input, 0, &cb)?;
            // SAFETY: configured units.
            unsafe {
                let st = AudioUnitInitialize(out_unit);
                if st != 0 {
                    return Err(format!("output AudioUnitInitialize failed ({st})"));
                }
                let st = AudioOutputUnitStart(out_unit);
                if st != 0 {
                    return Err(format!("output start failed ({st})"));
                }
                let st = AudioOutputUnitStart(input_unit);
                if st != 0 {
                    return Err(format!("input start failed ({st})"));
                }
            }
            Ok(())
        })();
        match setup {
            Ok(()) => {
                crate::zlog!(
                    "audio: {:?} -> {:?} @ {:.0} Hz, buffers in {} / out {} frames",
                    bridge.in_name,
                    bridge.out_name,
                    rate,
                    in_frames,
                    out_frames
                );
                Ok(bridge)
            }
            Err(e) => {
                bridge.stop();
                Err(e)
            }
        }
    }

    fn set_volume(&self, v: f32) {
        if let Some(sh) = self.shared() {
            sh.volume_bits.store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
        }
    }

    fn set_muted(&self, muted: bool) {
        if let Some(sh) = self.shared() {
            sh.muted.store(muted, Ordering::Relaxed);
        }
    }

    fn set_delay_ms(&self, ms: u32) {
        let f = (ms.min(500) as f64 * self.rate / 1000.0) as u32;
        if let Some(sh) = self.shared() {
            sh.delay_frames.store(f.min(RING_FRAMES as u32 / 2), Ordering::Relaxed);
        }
    }

    fn latency_info(&self) -> String {
        let Some(sh) = self.shared() else { return String::new() };
        let ms = |f: u32| f as f64 * 1000.0 / self.rate;
        let fill = sh.last_fill.load(Ordering::Relaxed);
        format!(
            "audio {:.0} kHz | io {}+{} fr | ring {:.1} ms | dev {:.1} ms | ≈{:.1} ms total | underruns {}",
            self.rate / 1000.0,
            self.in_frames,
            self.out_frames,
            ms(fill),
            ms(self.dev_latency_frames),
            ms(self.in_frames + self.out_frames + fill + self.dev_latency_frames),
            sh.underruns.load(Ordering::Relaxed)
        )
    }

    fn stop(&mut self) {
        dispose(self.input);
        dispose(self.output);
        self.input = std::ptr::null_mut();
        self.output = std::ptr::null_mut();
        if !self.shared.is_null() {
            // SAFETY: both units are disposed, so no callback can reference the state any more.
            drop(unsafe { Box::from_raw(self.shared) });
            self.shared = std::ptr::null_mut();
        }
    }
}

impl Drop for AudioBridge {
    fn drop(&mut self) {
        self.stop();
    }
}
