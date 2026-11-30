//! Capture devices, video modes and the mode-selection policy.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PixelFormat {
    Yuy2,
    Uyvy,
    Nv12,
    Mjpeg,
    Rgb32,
    Other,
}

impl PixelFormat {
    pub fn is_uncompressed(self) -> bool {
        matches!(self, PixelFormat::Yuy2 | PixelFormat::Uyvy | PixelFormat::Nv12 | PixelFormat::Rgb32)
    }
    /// Lower is better. Uncompressed packed 4:2:2 first (no decode, one texture), then NV12, MJPEG last.
    pub fn preference(self) -> u8 {
        match self {
            PixelFormat::Yuy2 => 0,
            PixelFormat::Nv12 => 1,
            PixelFormat::Uyvy => 2,
            PixelFormat::Rgb32 => 3,
            PixelFormat::Other => 8,
            PixelFormat::Mjpeg => 9,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            PixelFormat::Yuy2 => "YUY2",
            PixelFormat::Uyvy => "UYVY",
            PixelFormat::Nv12 => "NV12",
            PixelFormat::Mjpeg => "MJPEG",
            PixelFormat::Rgb32 => "RGB32",
            PixelFormat::Other => "OTHER",
        }
    }
    pub fn from_name(s: &str) -> Option<Self> {
        Some(match s.to_ascii_uppercase().as_str() {
            "YUY2" | "YUYV" => PixelFormat::Yuy2,
            "UYVY" | "2VUY" => PixelFormat::Uyvy,
            "NV12" | "420V" | "420F" => PixelFormat::Nv12,
            "MJPEG" | "MJPG" => PixelFormat::Mjpeg,
            "RGB32" | "BGRA" => PixelFormat::Rgb32,
            _ => return None,
        })
    }
    /// Bytes on the wire per frame (approx, for bandwidth display).
    pub fn frame_bytes(self, w: u32, h: u32) -> u64 {
        let px = w as u64 * h as u64;
        match self {
            PixelFormat::Yuy2 | PixelFormat::Uyvy => px * 2,
            PixelFormat::Nv12 => px * 3 / 2,
            PixelFormat::Rgb32 => px * 4,
            PixelFormat::Mjpeg | PixelFormat::Other => px / 4,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DeviceInfo {
    /// Human readable name, e.g. "UGREEN 15389".
    pub name: String,
    /// Stable unique id (Windows symbolic link / AVCaptureDevice.uniqueID).
    pub id: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct VideoMode {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub format: PixelFormat,
    /// Index of this mode in the platform's native list (MF native media type index /
    /// AVCaptureDevice.formats index). Platform-private, never persisted.
    pub native_index: u32,
}

impl VideoMode {
    pub fn fps(&self) -> f64 {
        self.fps_num as f64 / self.fps_den.max(1) as f64
    }
    /// Stable persisted key, e.g. "1920x1080@60:YUY2".
    pub fn key(&self) -> String {
        format!("{}x{}@{}:{}", self.width, self.height, fmt_fps(self.fps()), self.format.name())
    }
    /// UI label, e.g. "1920×1080 · 60 fps · YUY2".
    pub fn label(&self) -> String {
        format!("{}×{} · {} fps · {}", self.width, self.height, fmt_fps(self.fps()), self.format.name())
    }
    pub fn frame_interval_ns(&self) -> u64 {
        (1e9 / self.fps().max(1.0)) as u64
    }
    pub fn bandwidth_mb_s(&self) -> f64 {
        self.format.frame_bytes(self.width, self.height) as f64 * self.fps() / 1e6
    }
}

fn fmt_fps(f: f64) -> String {
    if (f - f.round()).abs() < 0.01 { format!("{}", f.round() as u32) } else { format!("{f:.2}") }
}

/// Remove duplicate modes (same key), keeping the first native index.
pub fn dedupe(modes: Vec<VideoMode>) -> Vec<VideoMode> {
    let mut out: Vec<VideoMode> = Vec::with_capacity(modes.len());
    for m in modes {
        if !out.iter().any(|o| o.key() == m.key()) {
            out.push(m);
        }
    }
    out
}

/// Sort for the mode picker: resolution desc, fps desc, format preference.
pub fn sort_for_picker(modes: &mut [VideoMode]) {
    modes.sort_by(|a, b| {
        (b.height, b.width)
            .cmp(&(a.height, a.width))
            .then(b.fps().partial_cmp(&a.fps()).unwrap_or(std::cmp::Ordering::Equal))
            .then(a.format.preference().cmp(&b.format.preference()))
    });
}

/// Mode-selection policy.
///
/// 1. If `preferred_key` matches a mode exactly, use it (the user's remembered choice).
/// 2. Otherwise target 1080p at the highest fps the card offers at 1080p (fps beats resolution).
/// 3. At that fps prefer an uncompressed format (YUY2 > NV12 > UYVY); MJPEG only if no
///    uncompressed mode reaches that fps.
/// 4. If the card has no 1080p mode, apply the same rule to the mode with the highest fps,
///    then the highest resolution.
pub fn select_mode(modes: &[VideoMode], preferred_key: Option<&str>) -> Option<usize> {
    if modes.is_empty() {
        return None;
    }
    if let Some(k) = preferred_key {
        if let Some(i) = modes.iter().position(|m| m.key() == k) {
            return Some(i);
        }
    }
    let pick = |cands: Vec<usize>| -> Option<usize> {
        let best_fps = cands.iter().map(|&i| modes[i].fps()).fold(0.0f64, f64::max);
        let at_fps: Vec<usize> = cands.into_iter().filter(|&i| (modes[i].fps() - best_fps).abs() < 0.5).collect();
        at_fps.into_iter().min_by_key(|&i| modes[i].format.preference())
    };
    let p1080: Vec<usize> = (0..modes.len()).filter(|&i| modes[i].width == 1920 && modes[i].height == 1080).collect();
    if !p1080.is_empty() {
        return pick(p1080);
    }
    let best_fps = modes.iter().map(|m| m.fps()).fold(0.0f64, f64::max);
    let fastest: Vec<usize> = (0..modes.len()).filter(|&i| (modes[i].fps() - best_fps).abs() < 0.5).collect();
    let max_px = fastest.iter().map(|&i| modes[i].width * modes[i].height).max().unwrap_or(0);
    pick(fastest.into_iter().filter(|&i| modes[i].width * modes[i].height == max_px).collect())
}

/// The cheapest mode to keep open while only watching for a signal (lowest bandwidth,
/// but at least 10 fps so signal changes are noticed quickly). Prefers uncompressed.
pub fn select_watch_mode(modes: &[VideoMode]) -> Option<usize> {
    (0..modes.len())
        .filter(|&i| modes[i].format.is_uncompressed() && modes[i].fps() >= 9.5)
        .min_by(|&a, &b| modes[a].bandwidth_mb_s().partial_cmp(&modes[b].bandwidth_mb_s()).unwrap())
        .or_else(|| (0..modes.len()).min_by_key(|&i| modes[i].width * modes[i].height))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn m(w: u32, h: u32, fps: u32, f: PixelFormat) -> VideoMode {
        VideoMode { width: w, height: h, fps_num: fps, fps_den: 1, format: f, native_index: 0 }
    }
    #[test]
    fn picks_1080p60_yuy2() {
        let modes = vec![
            m(2560, 1440, 30, PixelFormat::Yuy2),
            m(1920, 1080, 60, PixelFormat::Mjpeg),
            m(1920, 1080, 60, PixelFormat::Nv12),
            m(1920, 1080, 60, PixelFormat::Yuy2),
            m(1920, 1080, 30, PixelFormat::Yuy2),
        ];
        assert_eq!(select_mode(&modes, None), Some(3));
        assert_eq!(select_mode(&modes, Some("2560x1440@30:YUY2")), Some(0));
    }
    #[test]
    fn mjpeg_only_when_needed() {
        let modes = vec![m(1920, 1080, 30, PixelFormat::Yuy2), m(1920, 1080, 60, PixelFormat::Mjpeg)];
        assert_eq!(select_mode(&modes, None), Some(1));
    }
}
