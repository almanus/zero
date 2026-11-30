//! Turns `UiAction`s into config mutations plus a list of side effects for the platform
//! to execute. Pure logic, shared by both platforms.
use super::config::{ColorRange, Config, LsMode, PresentMode, Scaling};
use super::hotkeys::HotkeyAction;
use super::ui_model::{RuntimeInfo, SettingId, UiAction, Value};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Effects {
    /// Re-open capture with `config.device` (device or mode changed).
    pub restart_capture: bool,
    /// Re-open the audio bridge (enabled/input/output changed).
    pub restart_audio: bool,
    /// Volume/mute/offset changed: update the running bridge in place.
    pub update_audio: bool,
    /// Present mode / scaling / range / sharpen changed: update the renderer in place.
    pub update_render: bool,
    /// Always-on-top or LS window mode changed.
    pub update_window: bool,
    pub update_autostart: bool,
    pub update_auto_launch: bool,
    pub toggle_fullscreen: bool,
    pub toggle_stats: bool,
    pub toggle_test_pattern: bool,
    pub toggle_settings: Option<bool>,
    pub screenshot: bool,
    pub ls_scale_now: bool,
    pub ls_open_guide: bool,
    pub learn_no_signal: bool,
    pub open_config_file: bool,
    pub quit: bool,
    pub save_config: bool,
}

pub fn apply(cfg: &mut Config, rt: &RuntimeInfo, action: &UiAction) -> Effects {
    let mut fx = Effects::default();
    match action {
        UiAction::ToggleFullscreen | UiAction::Hotkey(HotkeyAction::Fullscreen) => {
            fx.toggle_fullscreen = true;
        }
        UiAction::ToggleMute | UiAction::Hotkey(HotkeyAction::Mute) => {
            cfg.audio.muted = !cfg.audio.muted;
            fx.update_audio = true;
            fx.save_config = true;
        }
        UiAction::ToggleStats | UiAction::Hotkey(HotkeyAction::Stats) => {
            cfg.ui.show_stats = !cfg.ui.show_stats;
            fx.toggle_stats = true;
            fx.save_config = true;
        }
        UiAction::ToggleTestPattern | UiAction::Hotkey(HotkeyAction::TestPattern) => fx.toggle_test_pattern = true,
        UiAction::Screenshot | UiAction::Hotkey(HotkeyAction::Screenshot) => fx.screenshot = true,
        UiAction::Quit | UiAction::Hotkey(HotkeyAction::Quit) => fx.quit = true,
        UiAction::OpenSettings | UiAction::Hotkey(HotkeyAction::Settings) => fx.toggle_settings = Some(true),
        UiAction::CloseSettings => fx.toggle_settings = Some(false),
        UiAction::Hotkey(HotkeyAction::LsScaleNow) => fx.ls_scale_now = true,
        UiAction::Press(id) => match id {
            SettingId::LsScaleNow => fx.ls_scale_now = true,
            SettingId::LsGuide => fx.ls_open_guide = true,
            SettingId::LearnNoSignal => fx.learn_no_signal = true,
            SettingId::OpenConfig => fx.open_config_file = true,
            SettingId::Quit => fx.quit = true,
            _ => {}
        },
        UiAction::Set(id, v) => {
            fx.save_config = true;
            match (id, v) {
                (SettingId::Device, Value::Index(i)) => {
                    if let Some(d) = rt.devices.get(*i) {
                        if cfg.device.id != d.id {
                            cfg.device.id = d.id.clone();
                            cfg.device.name = d.name.clone();
                            cfg.device.mode.clear(); // new device: automatic mode
                            fx.restart_capture = true;
                            fx.restart_audio = cfg.audio.input.is_empty();
                        }
                    }
                }
                (SettingId::Mode, Value::Index(i)) => {
                    if let Some(m) = rt.modes.get(*i) {
                        let k = m.key();
                        if cfg.device.mode != k || rt.current_mode != Some(*i) {
                            cfg.device.mode = k;
                            fx.restart_capture = true;
                        }
                    }
                }
                (SettingId::Present, Value::Index(i)) => {
                    cfg.video.present = if *i == 1 { PresentMode::Vsync } else { PresentMode::Tearing };
                    fx.update_render = true;
                }
                (SettingId::Scaling, Value::Index(i)) => {
                    cfg.video.scaling = [Scaling::Linear, Scaling::Integer, Scaling::Sharp, Scaling::Nearest][(*i).min(3)];
                    fx.update_render = true;
                }
                (SettingId::Range, Value::Index(i)) => {
                    cfg.video.range = [ColorRange::Auto, ColorRange::Limited, ColorRange::Full][(*i).min(2)];
                    fx.update_render = true;
                }
                (SettingId::Sharpen, Value::Float(f)) => {
                    cfg.video.sharpen = f.clamp(0.0, 1.0);
                    fx.update_render = true;
                }
                (SettingId::Sharpen, Value::Bool(b)) => {
                    cfg.video.sharpen = if *b { 0.5 } else { 0.0 };
                    fx.update_render = true;
                }
                (SettingId::AudioEnabled, Value::Bool(b)) => {
                    cfg.audio.enabled = *b;
                    fx.restart_audio = true;
                }
                (SettingId::AudioInput, Value::Index(i)) => {
                    cfg.audio.input = if *i == 0 { String::new() } else { rt.audio_inputs.get(i - 1).map(|d| d.name.clone()).unwrap_or_default() };
                    fx.restart_audio = true;
                }
                (SettingId::AudioOutput, Value::Index(i)) => {
                    cfg.audio.output = if *i == 0 { String::new() } else { rt.audio_outputs.get(i - 1).map(|d| d.name.clone()).unwrap_or_default() };
                    fx.restart_audio = true;
                }
                (SettingId::Volume, Value::Float(f)) => {
                    cfg.audio.volume = f.clamp(0.0, 1.0);
                    fx.update_audio = true;
                }
                (SettingId::AvOffset, Value::Float(f)) => {
                    cfg.audio.av_offset_ms = (f.round() as i32).clamp(0, 500);
                    fx.update_audio = true;
                }
                (SettingId::AutoOpen, Value::Bool(b)) => {
                    cfg.auto.enabled = *b;
                    fx.update_auto_launch = true;
                }
                (SettingId::Grace, Value::Float(f)) => {
                    cfg.auto.grace_secs = f.clamp(0.5, 60.0);
                    fx.update_auto_launch = true;
                }
                (SettingId::StartAtLogin, Value::Bool(b)) => {
                    cfg.auto.start_at_login = *b;
                    fx.update_autostart = true;
                }
                (SettingId::AlwaysOnTop, Value::Bool(b)) => {
                    cfg.window.always_on_top = *b;
                    fx.update_window = true;
                }
                (SettingId::LsMode, Value::Index(i)) => {
                    cfg.lossless.mode = [LsMode::Off, LsMode::Upscale, LsMode::Framegen, LsMode::Both][(*i).min(3)];
                    fx.update_window = true;
                    fx.update_render = true;
                }
                _ => fx.save_config = false,
            }
        }
    }
    fx
}

/// Lossless Scaling window policy derived from the LS mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LsWindowPolicy {
    /// LS needs a normal borderless window it can capture (always true; Zero never uses exclusive fullscreen).
    pub borderless_windowed: bool,
    /// Upscale modes: show the capture 1:1 in a window of the capture's size so LS has
    /// real pixels to upscale. Frame-gen only: keep the borderless fullscreen window.
    pub native_size_window: bool,
    /// Present every captured frame exactly once (never repeat frames: LSFG relies on it).
    pub present_once_per_frame: bool,
}

pub fn ls_window_policy(m: LsMode) -> LsWindowPolicy {
    LsWindowPolicy {
        borderless_windowed: true,
        native_size_window: matches!(m, LsMode::Upscale | LsMode::Both),
        present_once_per_frame: true,
    }
}
