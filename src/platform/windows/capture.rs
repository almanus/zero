//! Media Foundation capture. OWNER: Windows video agent.
//! Device/mode enumeration is implemented; `open` is a STUB.
use crate::core::modes::{DeviceInfo, PixelFormat, VideoMode};
use crate::platform::{CaptureBackend, CaptureSink};
use std::sync::Arc;
use windows::Win32::Media::MediaFoundation::*;
use windows::core::*;

/// A captured frame. Keeps the IMFSample (and its buffer) alive until dropped.
pub struct Frame {
    pub sample: IMFSample,
    pub arrival_ns: u64,
    pub device_age_ns: Option<u64>,
}
unsafe impl Send for Frame {}

pub struct Capture {}
unsafe impl Send for Capture {}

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
use windows::Win32::Foundation::E_FAIL;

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

pub(crate) fn read_native_modes(reader: &IMFSourceReader) -> Vec<VideoMode> {
    let mut out = Vec::new();
    let mut i = 0u32;
    unsafe {
        while let Ok(mt) = reader.GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, i) {
            let sub = mt.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
            let fs = mt.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            let fr = mt.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0);
            out.push(VideoMode {
                width: (fs >> 32) as u32,
                height: fs as u32,
                fps_num: (fr >> 32) as u32,
                fps_den: (fr as u32).max(1),
                format: subtype_to_format(&sub),
                native_index: i,
            });
            i += 1;
        }
    }
    out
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

    fn list_modes(device: &DeviceInfo) -> std::result::Result<Vec<VideoMode>, String> {
        unsafe {
            let a = find_activate(device).map_err(|e| format!("device not found: {e}"))?;
            let src: IMFMediaSource = a.ActivateObject().map_err(|e| e.to_string())?;
            let reader = MFCreateSourceReaderFromMediaSource(&src, None).map_err(|e| e.to_string())?;
            let modes = read_native_modes(&reader);
            drop(reader);
            let _ = src.Shutdown();
            let _ = a.ShutdownObject();
            Ok(modes)
        }
    }

    fn open(_device: &DeviceInfo, _mode: &VideoMode, _sink: Arc<CaptureSink<Frame>>) -> std::result::Result<Self, String> {
        Err("capture not implemented yet".into())
    }

    fn stop(&mut self) {}
}
