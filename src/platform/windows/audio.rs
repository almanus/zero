//! WASAPI audio bridge: capture card endpoint -> output endpoint, event-driven, smallest
//! glitch-free period (IAudioClient3), MMCSS "Pro Audio", drift-compensated ring buffer
//! with a configurable delay for A/V sync. OWNER: Windows audio/system agent. STUB.
use crate::core::config::AudioCfg;
use crate::core::ui_model::AudioDevice;
use crate::platform::AudioBackend;

pub struct AudioBridge {}

impl AudioBackend for AudioBridge {
    fn list_inputs() -> Vec<AudioDevice> {
        vec![]
    }
    fn list_outputs() -> Vec<AudioDevice> {
        vec![]
    }
    fn start(_cfg: &AudioCfg, _video_device_name: &str) -> Result<Self, String> {
        Err("audio not implemented yet".into())
    }
    fn set_volume(&self, _v: f32) {}
    fn set_muted(&self, _muted: bool) {}
    fn set_delay_ms(&self, _ms: u32) {}
    fn latency_info(&self) -> String {
        String::new()
    }
    fn stop(&mut self) {}
}
