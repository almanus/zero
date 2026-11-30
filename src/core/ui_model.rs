//! Platform-neutral description of the UI (settings sheet + bottom bar).
//!
//! Each platform renders these rows with native-feeling widgets (Direct2D on Windows,
//! AppKit on macOS) and reports user input back as `UiAction`s, which `controller::apply`
//! turns into config changes and side effects. This keeps both UIs identical in content.
use super::config::{ColorRange, Config, LsMode, PresentMode, Scaling};
use super::hotkeys::{HotkeyAction, HotkeyMap};
use super::modes::{DeviceInfo, VideoMode};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDevice {
    pub name: String,
    pub id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LsStatus {
    /// Not Windows.
    Unsupported,
    NotInstalled,
    Installed,
    Running,
}

/// Live state the UI needs besides the config.
#[derive(Clone, Debug)]
pub struct RuntimeInfo {
    pub devices: Vec<DeviceInfo>,
    pub current_device: Option<usize>,
    /// Modes of the current device, already deduped and sorted for the picker.
    pub modes: Vec<VideoMode>,
    pub current_mode: Option<usize>,
    pub audio_inputs: Vec<AudioDevice>,
    pub audio_outputs: Vec<AudioDevice>,
    pub ls_status: LsStatus,
    pub fullscreen: bool,
    pub test_pattern: bool,
    /// Short status for the bar, e.g. "No signal", "Reconnecting…", or empty when fine.
    pub status: String,
}

impl Default for RuntimeInfo {
    fn default() -> Self {
        RuntimeInfo {
            devices: vec![],
            current_device: None,
            modes: vec![],
            current_mode: None,
            audio_inputs: vec![],
            audio_outputs: vec![],
            ls_status: if cfg!(windows) { LsStatus::NotInstalled } else { LsStatus::Unsupported },
            fullscreen: true,
            test_pattern: false,
            status: String::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SettingId {
    Device,
    Mode,
    Present,
    Range,
    Scaling,
    Sharpen,
    AudioEnabled,
    AudioInput,
    AudioOutput,
    Volume,
    AvOffset,
    AutoOpen,
    Grace,
    StartAtLogin,
    AlwaysOnTop,
    LsMode,
    LsScaleNow,
    LsGuide,
    LearnNoSignal,
    OpenConfig,
    Quit,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Control {
    Toggle(bool),
    /// Drop-down list.
    Choice { options: Vec<String>, selected: Option<usize> },
    /// Small segmented control (2-4 short options).
    Segmented { options: Vec<&'static str>, selected: usize },
    Slider { value: f32, min: f32, max: f32, step: f32, unit: &'static str },
    Button(&'static str),
    /// Read-only text (right aligned).
    Info(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub id: SettingId,
    pub label: String,
    /// Optional one-line explanation under the label (e.g. latency cost).
    pub detail: Option<String>,
    pub control: Control,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Section {
    pub title: &'static str,
    pub rows: Vec<Row>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Bool(bool),
    Index(usize),
    Float(f32),
}

#[derive(Clone, Debug, PartialEq)]
pub enum UiAction {
    Set(SettingId, Value),
    Press(SettingId),
    Hotkey(HotkeyAction),
    ToggleFullscreen,
    ToggleMute,
    ToggleStats,
    ToggleTestPattern,
    Screenshot,
    OpenSettings,
    CloseSettings,
    Quit,
}

/// Buttons on the bottom bar, left to right after the status label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarButton {
    Mute,
    Stats,
    TestPattern,
    Fullscreen,
    Settings,
}

impl BarButton {
    pub const ALL: [BarButton; 5] = [BarButton::Mute, BarButton::Stats, BarButton::TestPattern, BarButton::Fullscreen, BarButton::Settings];
    pub fn action(self) -> UiAction {
        match self {
            BarButton::Mute => UiAction::ToggleMute,
            BarButton::Stats => UiAction::ToggleStats,
            BarButton::TestPattern => UiAction::ToggleTestPattern,
            BarButton::Fullscreen => UiAction::ToggleFullscreen,
            BarButton::Settings => UiAction::OpenSettings,
        }
    }
    pub fn tooltip(self) -> &'static str {
        match self {
            BarButton::Mute => "Mute",
            BarButton::Stats => "Stats overlay",
            BarButton::TestPattern => "Latency stopwatch",
            BarButton::Fullscreen => "Fullscreen",
            BarButton::Settings => "Settings",
        }
    }
}

pub fn ls_mode_detail(m: LsMode) -> &'static str {
    match m {
        LsMode::Off => "Pure capture path. Lowest latency (default).",
        LsMode::Upscale => "Zero shows a 1:1 window, LS upscales it. Costs an extra capture + present (a few ms).",
        LsMode::Framegen => "LSFG waits for the next real frame to interpolate: roughly +10-20 ms plus GPU load.",
        LsMode::Both => "Upscale + frame generation. Highest latency of the four.",
    }
}

pub fn present_detail(p: PresentMode) -> &'static str {
    match p {
        PresentMode::Tearing => "Shows each frame the instant it arrives. Lowest latency, may tear.",
        PresentMode::Vsync => "Waits for the display refresh. No tearing, up to one refresh more latency.",
    }
}

pub fn build_settings(cfg: &Config, rt: &RuntimeInfo, hk: &HotkeyMap) -> Vec<Section> {
    let mut out = Vec::new();

    out.push(Section {
        title: "Video",
        rows: vec![
            Row {
                id: SettingId::Device,
                label: "Device".into(),
                detail: None,
                control: Control::Choice { options: rt.devices.iter().map(|d| d.name.clone()).collect(), selected: rt.current_device },
            },
            Row {
                id: SettingId::Mode,
                label: "Mode".into(),
                detail: rt.current_mode.and_then(|i| rt.modes.get(i)).map(|m| {
                    if m.format.is_uncompressed() { format!("Uncompressed, {:.0} MB/s over USB", m.bandwidth_mb_s()) } else { "Compressed: needs decoding, adds latency".into() }
                }),
                control: Control::Choice { options: rt.modes.iter().map(|m| m.label()).collect(), selected: rt.current_mode },
            },
            Row {
                id: SettingId::Present,
                label: "Presentation".into(),
                detail: Some(present_detail(cfg.video.present).into()),
                control: Control::Segmented { options: vec!["Instant", "VSync"], selected: (cfg.video.present == PresentMode::Vsync) as usize },
            },
            Row {
                id: SettingId::Scaling,
                label: "Scaling".into(),
                detail: None,
                control: Control::Segmented {
                    options: vec!["Smooth", "Integer", "Sharp", "Nearest"],
                    selected: match cfg.video.scaling {
                        Scaling::Linear => 0,
                        Scaling::Integer => 1,
                        Scaling::Sharp => 2,
                        Scaling::Nearest => 3,
                    },
                },
            },
            Row {
                id: SettingId::Sharpen,
                label: "Sharpen".into(),
                detail: Some("Cheap single-pass sharpen. Off by default.".into()),
                control: Control::Slider { value: cfg.video.sharpen, min: 0.0, max: 1.0, step: 0.05, unit: "" },
            },
            Row {
                id: SettingId::Range,
                label: "Color range".into(),
                detail: Some("Xbox: Auto/Limited unless the console is set to PC RGB.".into()),
                control: Control::Segmented {
                    options: vec!["Auto", "Limited", "Full"],
                    selected: match cfg.video.range {
                        ColorRange::Auto => 0,
                        ColorRange::Limited => 1,
                        ColorRange::Full => 2,
                    },
                },
            },
        ],
    });

    let mut audio_rows = vec![Row { id: SettingId::AudioEnabled, label: "Play console audio".into(), detail: None, control: Control::Toggle(cfg.audio.enabled) }];
    if cfg.audio.enabled {
        let mut inputs = vec!["Automatic (capture card)".to_string()];
        inputs.extend(rt.audio_inputs.iter().map(|d| d.name.clone()));
        let in_sel = if cfg.audio.input.is_empty() { 0 } else { rt.audio_inputs.iter().position(|d| d.name == cfg.audio.input).map(|i| i + 1).unwrap_or(0) };
        let mut outputs = vec!["System default".to_string()];
        outputs.extend(rt.audio_outputs.iter().map(|d| d.name.clone()));
        let out_sel = if cfg.audio.output.is_empty() { 0 } else { rt.audio_outputs.iter().position(|d| d.name == cfg.audio.output).map(|i| i + 1).unwrap_or(0) };
        audio_rows.extend([
            Row { id: SettingId::AudioInput, label: "Input".into(), detail: None, control: Control::Choice { options: inputs, selected: Some(in_sel) } },
            Row { id: SettingId::AudioOutput, label: "Output".into(), detail: None, control: Control::Choice { options: outputs, selected: Some(out_sel) } },
            Row {
                id: SettingId::Volume,
                label: "Volume".into(),
                detail: None,
                control: Control::Slider { value: cfg.audio.volume, min: 0.0, max: 1.0, step: 0.05, unit: "%" },
            },
            Row {
                id: SettingId::AvOffset,
                label: "Audio delay".into(),
                detail: Some("Delays audio to line up with the picture.".into()),
                control: Control::Slider { value: cfg.audio.av_offset_ms as f32, min: 0.0, max: 200.0, step: 5.0, unit: "ms" },
            },
        ]);
    }
    out.push(Section { title: "Audio", rows: audio_rows });

    out.push(Section {
        title: "Behavior",
        rows: vec![
            Row {
                id: SettingId::AutoOpen,
                label: "Open and close with the console".into(),
                detail: Some("A tiny background agent watches for the signal.".into()),
                control: Control::Toggle(cfg.auto.enabled),
            },
            Row {
                id: SettingId::Grace,
                label: "Close after no signal for".into(),
                detail: None,
                control: Control::Slider { value: cfg.auto.grace_secs, min: 1.0, max: 15.0, step: 0.5, unit: "s" },
            },
            Row { id: SettingId::StartAtLogin, label: "Start at login".into(), detail: None, control: Control::Toggle(cfg.auto.start_at_login) },
            Row { id: SettingId::AlwaysOnTop, label: "Always on top".into(), detail: None, control: Control::Toggle(cfg.window.always_on_top) },
            Row {
                id: SettingId::LearnNoSignal,
                label: "Learn \"no signal\" screen".into(),
                detail: Some("Press while the console is off so Zero recognises the card's idle screen.".into()),
                control: Control::Button("Learn"),
            },
        ],
    });

    if rt.ls_status != LsStatus::Unsupported {
        let status = match rt.ls_status {
            LsStatus::NotInstalled => "Not installed",
            LsStatus::Installed => "Installed",
            LsStatus::Running => "Running",
            LsStatus::Unsupported => "",
        };
        out.push(Section {
            title: "Lossless Scaling",
            rows: vec![
                Row { id: SettingId::LsGuide, label: "Status".into(), detail: None, control: Control::Info(status.into()) },
                Row {
                    id: SettingId::LsMode,
                    label: "Mode".into(),
                    detail: Some(ls_mode_detail(cfg.lossless.mode).into()),
                    control: Control::Segmented {
                        options: vec!["Off", "Upscale", "Frame gen", "Both"],
                        selected: match cfg.lossless.mode {
                            LsMode::Off => 0,
                            LsMode::Upscale => 1,
                            LsMode::Framegen => 2,
                            LsMode::Both => 3,
                        },
                    },
                },
                Row {
                    id: SettingId::LsScaleNow,
                    label: "Scale now".into(),
                    detail: Some(format!("Focuses Zero and sends LS's hotkey ({}).", cfg.lossless.ls_hotkey)),
                    control: Control::Button("Scale now"),
                },
                Row { id: SettingId::LsGuide, label: "Setup guide".into(), detail: None, control: Control::Button("Open guide") },
            ],
        });
    }

    let hk_line = |a: HotkeyAction, name: &str| format!("{name}: {}", hk.label_for(a));
    out.push(Section {
        title: "Hotkeys",
        rows: vec![
            Row {
                id: SettingId::OpenConfig,
                label: "Hotkeys".into(),
                detail: Some(
                    [
                        hk_line(HotkeyAction::Fullscreen, "Fullscreen"),
                        hk_line(HotkeyAction::Mute, "Mute"),
                        hk_line(HotkeyAction::Stats, "Stats"),
                        hk_line(HotkeyAction::Screenshot, "Screenshot"),
                        hk_line(HotkeyAction::TestPattern, "Stopwatch"),
                        hk_line(HotkeyAction::Quit, "Quit"),
                    ]
                    .join("   "),
                ),
                control: Control::Button("Edit config"),
            },
            Row { id: SettingId::Quit, label: "Quit Zero".into(), detail: None, control: Control::Button("Quit") },
        ],
    });
    out
}
