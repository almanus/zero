//! Persistent configuration (plain TOML, hand-editable).
//!
//! Location: Windows `%APPDATA%\Zero\config.toml`, macOS `~/Library/Application Support/Zero/config.toml`.
//! Unknown keys are ignored and missing keys take defaults, so old files keep working.
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PresentMode {
    /// Present immediately on frame arrival with tearing allowed (lowest latency).
    Tearing,
    /// Present on vblank (no tearing, up to one refresh interval more latency).
    Vsync,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ColorRange {
    /// Limited (16-235) for YUV sources, which is what HDMI video almost always is.
    Auto,
    Limited,
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scaling {
    /// Bilinear to fit, aspect-correct.
    Linear,
    /// Largest integer multiple that fits (pixel-perfect, may letterbox).
    Integer,
    /// Integer pre-scale + bilinear for the remainder ("sharp bilinear").
    Sharp,
    /// Nearest neighbour to fit.
    Nearest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LsMode {
    Off,
    Upscale,
    Framegen,
    Both,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DeviceCfg {
    /// Last used capture device name (matched first by id, then by name).
    pub name: String,
    pub id: String,
    /// Remembered mode key, e.g. "1920x1080@60:YUY2". Empty = automatic (best 1080p).
    pub mode: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoCfg {
    pub present: PresentMode,
    pub range: ColorRange,
    pub scaling: Scaling,
    /// 0.0 = off (default). 0.1..1.0 = strength of the cheap sharpen pass.
    pub sharpen: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioCfg {
    pub enabled: bool,
    /// Capture endpoint name. Empty = auto (the endpoint belonging to the capture card).
    pub input: String,
    /// Render endpoint name. Empty = system default output.
    pub output: String,
    /// 0.0..1.0
    pub volume: f32,
    pub muted: bool,
    /// Extra delay applied to audio (ms) so it lines up with video (0..500).
    pub av_offset_ms: i32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowCfg {
    pub fullscreen: bool,
    pub always_on_top: bool,
    /// Windowed-mode rectangle (physical pixels). 0 width = centered default.
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoCfg {
    /// Open the viewer when the console turns on, close it when it turns off.
    pub enabled: bool,
    /// Seconds without signal before the viewer closes.
    pub grace_secs: f32,
    pub start_at_login: bool,
    /// Learned fingerprints of the card's "no signal" screen (hex). Filled automatically.
    pub no_signal_fingerprints: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiCfg {
    /// Hide cursor and bar after this many ms without mouse movement.
    pub autohide_ms: u32,
    pub show_stats: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeysCfg {
    pub fullscreen: String,
    pub mute: String,
    pub stats: String,
    pub screenshot: String,
    pub quit: String,
    pub settings: String,
    pub test_pattern: String,
    pub ls_scale_now: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LosslessCfg {
    /// Windows only. Off = pure low-latency path.
    pub mode: LsMode,
    /// The hotkey configured inside Lossless Scaling (what "Scale now" sends).
    pub ls_hotkey: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub device: DeviceCfg,
    pub video: VideoCfg,
    pub audio: AudioCfg,
    pub window: WindowCfg,
    pub auto: AutoCfg,
    pub ui: UiCfg,
    pub hotkeys: HotkeysCfg,
    pub lossless: LosslessCfg,
}

impl Default for VideoCfg {
    fn default() -> Self {
        Self { present: PresentMode::Tearing, range: ColorRange::Auto, scaling: Scaling::Linear, sharpen: 0.0 }
    }
}
impl Default for AudioCfg {
    fn default() -> Self {
        Self { enabled: true, input: String::new(), output: String::new(), volume: 1.0, muted: false, av_offset_ms: 0 }
    }
}
impl Default for WindowCfg {
    fn default() -> Self {
        Self { fullscreen: true, always_on_top: false, x: 0, y: 0, width: 0, height: 0 }
    }
}
impl Default for AutoCfg {
    fn default() -> Self {
        Self { enabled: true, grace_secs: 3.0, start_at_login: true, no_signal_fingerprints: Vec::new() }
    }
}
impl Default for UiCfg {
    fn default() -> Self {
        Self { autohide_ms: 1500, show_stats: false }
    }
}
impl Default for HotkeysCfg {
    fn default() -> Self {
        Self {
            fullscreen: "F11".into(),
            mute: "Ctrl+M".into(),
            stats: "F3".into(),
            screenshot: "F12".into(),
            quit: "Ctrl+Q".into(),
            settings: "Ctrl+Comma".into(),
            test_pattern: "F9".into(),
            ls_scale_now: "Ctrl+Shift+L".into(),
        }
    }
}
impl Default for LosslessCfg {
    fn default() -> Self {
        Self { mode: LsMode::Off, ls_hotkey: "Ctrl+Alt+S".into() }
    }
}

pub fn config_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("ZERO_CONFIG_DIR") {
        return PathBuf::from(d);
    }
    #[cfg(windows)]
    {
        if let Some(a) = std::env::var_os("APPDATA") {
            return PathBuf::from(a).join("Zero");
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(h) = std::env::var_os("HOME") {
            return PathBuf::from(h).join("Library/Application Support/Zero");
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        if let Some(h) = std::env::var_os("HOME") {
            return PathBuf::from(h).join(".config/zero");
        }
    }
    PathBuf::from(".")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

const HEADER: &str = r#"# Zero configuration. Edit while Zero is closed (or use the settings sheet).
# Hotkey syntax: modifiers Ctrl/Alt/Shift/Cmd joined with '+', e.g. "Ctrl+Shift+F", "F11", "Ctrl+Comma".
# present = "tearing" (lowest latency) | "vsync";  range = "auto" | "limited" | "full"
# scaling = "linear" | "integer" | "sharp" | "nearest";  sharpen = 0.0 (off) .. 1.0
# lossless.mode = "off" | "upscale" | "framegen" | "both"  (Windows only)

"#;

impl Config {
    /// Load the config, falling back to defaults on any error (and keeping a copy of a broken file).
    pub fn load() -> Config {
        let p = config_path();
        match std::fs::read_to_string(&p) {
            Ok(s) => match toml::from_str::<Config>(&s) {
                Ok(c) => c.sanitized(),
                Err(e) => {
                    crate::zlog!("config parse error ({e}); using defaults, broken file kept as config.toml.bad");
                    let _ = std::fs::copy(&p, p.with_extension("toml.bad"));
                    Config::default()
                }
            },
            Err(_) => {
                let c = Config::default();
                let _ = c.save();
                c
            }
        }
    }

    /// Atomic save (write temp file, then rename).
    pub fn save(&self) -> std::io::Result<()> {
        let dir = config_dir();
        std::fs::create_dir_all(&dir)?;
        let body = toml::to_string_pretty(self).map_err(|e| std::io::Error::other(e.to_string()))?;
        let tmp = dir.join("config.toml.tmp");
        std::fs::write(&tmp, format!("{HEADER}{body}"))?;
        std::fs::rename(&tmp, config_path())
    }

    pub fn sanitized(mut self) -> Config {
        self.audio.volume = self.audio.volume.clamp(0.0, 1.0);
        self.audio.av_offset_ms = self.audio.av_offset_ms.clamp(0, 500);
        self.video.sharpen = self.video.sharpen.clamp(0.0, 1.0);
        self.auto.grace_secs = self.auto.grace_secs.clamp(0.5, 60.0);
        self.ui.autohide_ms = self.ui.autohide_ms.clamp(300, 10_000);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roundtrip_and_partial() {
        let c = Config::default();
        let s = toml::to_string_pretty(&c).unwrap();
        let back: Config = toml::from_str(&s).unwrap();
        assert_eq!(c, back);
        let partial: Config = toml::from_str("[video]\npresent = \"vsync\"\n").unwrap();
        assert_eq!(partial.video.present, PresentMode::Vsync);
        assert_eq!(partial.hotkeys.fullscreen, "F11");
    }
}
