//! Direct2D/DirectWrite UI drawn into the video swap chain's back buffer, after the video
//! pass, only when something is visible (bar, settings sheet, stats, toast, stopwatch).
//! When nothing is visible `wants_draw` is false and the renderer skips D2D entirely, so the
//! UI costs nothing while playing. OWNER: Windows UI agent. This file is the API CONTRACT
//! (currently a no-op stub); keep the public signatures stable.
use crate::core::hotkeys::{Key, Mods};
use crate::core::stats::StatsSnapshot;
use crate::core::ui_model::{Section, UiAction};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::Dxgi::IDXGISwapChain1;

/// Everything the UI needs to draw one frame. Built by the app/render thread.
pub struct UiFrameState<'a> {
    pub now_ns: u64,
    /// Settings sheet content (only read while the sheet is open).
    pub sections: &'a [Section],
    /// Stats overlay content (None = overlay off).
    pub stats: Option<&'a StatsSnapshot>,
    /// Extra overlay lines (capture mode, present mode, audio latency...).
    pub stats_lines: &'a [String],
    /// Bar label, e.g. "UGREEN 15389 · 1920×1080 · 60 fps · YUY2".
    pub mode_label: &'a str,
    /// Status text, e.g. "No signal". Empty when fine.
    pub status: &'a str,
    pub muted: bool,
    pub fullscreen: bool,
    /// Latency stopwatch overlay on.
    pub stopwatch: bool,
    /// Video destination rectangle in back-buffer pixels (x, y, w, h).
    pub video_rect: [f32; 4],
    /// DPI scale (1.0 = 96 dpi).
    pub dpi_scale: f32,
    /// Dark mode (follow system).
    pub dark: bool,
}

pub struct Ui {}

impl Ui {
    /// Create D2D/DWrite resources on the same D3D11 device as the video renderer
    /// (device must be created with D3D11_CREATE_DEVICE_BGRA_SUPPORT).
    pub fn new(_device: &ID3D11Device) -> windows::core::Result<Ui> {
        Ok(Ui {})
    }
    /// Swap chain is about to be resized: release any reference to the back buffer.
    pub fn release_targets(&mut self) {}
    /// True if anything must be drawn this frame.
    pub fn wants_draw(&self, _now_ns: u64) -> bool {
        false
    }
    /// True while an animation runs (renderer should redraw at display rate even without new video).
    pub fn is_animating(&self, _now_ns: u64) -> bool {
        false
    }
    /// Draw onto the current back buffer of `swapchain` (call after the video draw, before Present).
    pub fn draw(&mut self, _swapchain: &IDXGISwapChain1, _st: &UiFrameState) -> windows::core::Result<()> {
        Ok(())
    }
    /// Mouse moved (client pixels). Reveals the bar and cursor.
    pub fn on_mouse_move(&mut self, _x: f32, _y: f32, _now_ns: u64) {}
    /// Left button. Returns an action if a control was activated.
    pub fn on_mouse_button(&mut self, _x: f32, _y: f32, _down: bool, _now_ns: u64) -> Option<UiAction> {
        None
    }
    /// Wheel (positive = up). Used for scrolling the sheet / sliders.
    pub fn on_mouse_wheel(&mut self, _x: f32, _y: f32, _delta: f32, _now_ns: u64) -> Option<UiAction> {
        None
    }
    /// Key press while the window has focus, before hotkeys are matched. Return Some to consume.
    pub fn on_key(&mut self, _key: Key, _mods: Mods, _now_ns: u64) -> Option<UiAction> {
        None
    }
    /// Mouse left the window.
    pub fn on_mouse_leave(&mut self, _now_ns: u64) {}
    pub fn set_settings_open(&mut self, _open: bool, _now_ns: u64) {}
    pub fn settings_open(&self) -> bool {
        false
    }
    /// Whether the OS cursor should be visible (auto-hide while playing).
    pub fn cursor_visible(&self, _now_ns: u64) -> bool {
        true
    }
    /// Show a short message (e.g. "Screenshot saved") for ~2 s.
    pub fn toast(&mut self, _msg: &str, _now_ns: u64) {}
    pub fn set_autohide_ms(&mut self, _ms: u32) {}
}
