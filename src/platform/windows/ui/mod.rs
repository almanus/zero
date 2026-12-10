//! Direct2D/DirectWrite UI drawn into the video swap chain's back buffer, after the video
//! pass, only when something is visible (bar, settings sheet, stats, toast, stopwatch).
//! When nothing is visible `wants_draw` is false and the renderer skips D2D entirely, so the
//! UI costs nothing while playing. OWNER: Windows UI agent. The public items of this module
//! are the API CONTRACT used by the renderer; keep the signatures stable.
//!
//! Integration notes for the renderer:
//! * Call `draw` when `wants_draw(now)` is true **or** `st.stats.is_some() || st.stopwatch`
//!   (`needs_draw` does exactly that). Overlays toggled by a hotkey are also picked up through
//!   `on_key` (it requests one probe frame) and `set_overlays`.
//! * Redraw at display rate while `is_animating(now)` is true, even without new video.
//! * Call `release_targets` before `ResizeBuffers` and before releasing/recreating the swap chain.
//! * Mouse coordinates are client pixels (= back-buffer pixels); wheel delta is in notches
//!   (WHEEL_DELTA = 1.0; raw WHEEL_DELTA units are tolerated).
//! * Optional: after `on_mouse_move`, `take_action` yields live slider values while dragging
//!   (the final value is always returned by `on_mouse_button` on release).
mod anim;
mod draw;
mod gfx;
mod glass;
mod layout;
mod state;
mod theme;

use crate::core::hotkeys::{Key, Mods};
use crate::core::stats::StatsSnapshot;
use crate::core::ui_model::{Control, Section, SettingId, UiAction};
use windows::Win32::Foundation::D2DERR_RECREATE_TARGET;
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

pub struct Ui {
    g: gfx::Gfx,
    s: state::UiState,
    sbuf: String,
    sbuf2: String,
    last_cpu_ns: u64,
    target_failed: bool,
}

impl Ui {
    /// Create D2D/DWrite resources on the same D3D11 device as the video renderer
    /// (device must be created with D3D11_CREATE_DEVICE_BGRA_SUPPORT).
    pub fn new(device: &ID3D11Device) -> windows::core::Result<Ui> {
        Ok(Ui { g: gfx::Gfx::new(device)?, s: state::UiState::new(), sbuf: String::with_capacity(256), sbuf2: String::with_capacity(256), last_cpu_ns: 0, target_failed: false })
    }
    /// Swap chain is about to be resized: release any reference to the back buffer.
    pub fn release_targets(&mut self) {
        self.g.release_target();
    }
    /// True if anything must be drawn this frame.
    pub fn wants_draw(&self, now_ns: u64) -> bool {
        self.s.wants_draw(now_ns)
    }
    /// `wants_draw` plus the overlays carried by the frame state.
    pub fn needs_draw(&self, st: &UiFrameState) -> bool {
        st.stats.is_some() || st.stopwatch || self.s.wants_draw(st.now_ns)
    }
    /// True while an animation runs (renderer should redraw at display rate even without new video).
    pub fn is_animating(&self, now_ns: u64) -> bool {
        self.s.is_animating(now_ns)
    }
    /// Draw onto the current back buffer of `swapchain` (call after the video draw, before Present).
    pub fn draw(&mut self, swapchain: &IDXGISwapChain1, st: &UiFrameState) -> windows::core::Result<()> {
        let t0 = std::time::Instant::now();
        let now = st.now_ns;
        let px = if st.dpi_scale.is_finite() && st.dpi_scale >= 0.5 { st.dpi_scale.min(8.0) } else { 1.0 };
        self.s.begin_frame(st.stats.is_some(), st.stopwatch, now, px);
        self.s.volume = volume_of(st.sections);
        let bar_a = anim::ease_out(self.s.bar_t(now));
        let sheet_t = self.s.sheet_fade.t(now);
        if bar_a <= 0.0 {
            self.s.bar_drawn = false;
        }
        if sheet_t <= 0.0 {
            self.s.sheet.valid = false;
        }
        if bar_a <= 0.0 && sheet_t <= 0.0 && self.s.toast_alpha(now) <= 0.0 && st.stats.is_none() && !st.stopwatch {
            return Ok(());
        }
        let (w, h) = match self.g.ensure_target(swapchain) {
            Ok(v) => v,
            Err(e) => {
                if !self.target_failed {
                    crate::zlog!("ui: cannot draw into the swap chain back buffer: {e}");
                    self.target_failed = true;
                }
                return Ok(());
            }
        };
        self.target_failed = false;
        self.s.win = (w as f32 / px, h as f32 / px);
        self.g.begin(px)?;
        draw::frame(&mut self.g, &mut self.s, st, &mut self.sbuf, &mut self.sbuf2, bar_a, sheet_t);
        let r = self.g.end();
        self.last_cpu_ns = t0.elapsed().as_nanos() as u64;
        if let Err(e) = &r && e.code() == D2DERR_RECREATE_TARGET {
            self.g.release_target();
        }
        r
    }
    /// Mouse moved (client pixels). Reveals the bar and cursor.
    pub fn on_mouse_move(&mut self, x: f32, y: f32, now_ns: u64) {
        self.s.on_mouse_move(x, y, now_ns);
    }
    /// Left button. Returns an action if a control was activated.
    pub fn on_mouse_button(&mut self, x: f32, y: f32, down: bool, now_ns: u64) -> Option<UiAction> {
        self.s.on_mouse_button(x, y, down, now_ns)
    }
    /// Wheel (positive = up). Used for scrolling the sheet / sliders.
    pub fn on_mouse_wheel(&mut self, x: f32, y: f32, delta: f32, now_ns: u64) -> Option<UiAction> {
        self.s.on_mouse_wheel(x, y, delta, now_ns)
    }
    /// Key press while the window has focus, before hotkeys are matched. Return Some to consume.
    /// (Keys swallowed without an effect of their own come back as `UiAction::OpenSettings`,
    /// which is a no-op because it is only returned while the sheet is already open.)
    pub fn on_key(&mut self, key: Key, mods: Mods, now_ns: u64) -> Option<UiAction> {
        self.s.on_key(key, mods, now_ns)
    }
    /// Mouse left the window.
    pub fn on_mouse_leave(&mut self, now_ns: u64) {
        self.s.on_mouse_leave(now_ns);
    }
    pub fn set_settings_open(&mut self, open: bool, now_ns: u64) {
        self.s.set_settings_open(open, now_ns);
    }
    pub fn settings_open(&self) -> bool {
        self.s.sheet_open
    }
    /// Whether the OS cursor should be visible (auto-hide while playing).
    pub fn cursor_visible(&self, now_ns: u64) -> bool {
        self.s.cursor_visible(now_ns)
    }
    /// Show a short message (e.g. "Screenshot saved") for ~2 s.
    pub fn toast(&mut self, msg: &str, now_ns: u64) {
        self.s.toast(msg, now_ns);
    }
    pub fn set_autohide_ms(&mut self, ms: u32) {
        self.s.autohide_ns = (ms.max(250) as u64) * anim::MS;
    }

    // ---------------------------------------------------------------- additions

    /// Tell the UI right away that the stats / stopwatch overlay was toggled (e.g. by a
    /// global hotkey), so `wants_draw` turns true without waiting for a frame.
    pub fn set_overlays(&mut self, stats: bool, stopwatch: bool, now_ns: u64) {
        if stopwatch && !self.s.stopwatch_on {
            self.s.stopwatch_t0 = now_ns;
        }
        self.s.stats_on = stats;
        self.s.stopwatch_on = stopwatch;
    }
    /// Latest live slider value while dragging (optional; see module docs).
    pub fn take_action(&mut self) -> Option<UiAction> {
        self.s.pending.take()
    }
    /// CPU time of the last `draw` that rendered something (QPC), in microseconds.
    pub fn last_draw_cpu_us(&self) -> f32 {
        self.last_cpu_ns as f32 / 1000.0
    }
    /// Font families resolved at startup: [text, display, icons, mono].
    pub fn font_families(&self) -> [&str; 4] {
        [self.g.font_family(0), self.g.font_family(1), self.g.font_family(2), self.g.font_family(3)]
    }
    /// Screen rect (client px, x y w h) of a settings row's control as last drawn. For tests/demos.
    #[doc(hidden)]
    pub fn debug_control_rect(&self, id: SettingId) -> Option<[f32; 4]> {
        let s = &self.s;
        if !s.sheet.valid {
            return None;
        }
        let r = s.sheet.rows.iter().find(|r| r.id == id)?;
        let c = s.sheet.to_screen(r.ctl, s.scroll);
        let k = s.scale;
        Some([c.x * k, c.y * k, c.w * k, c.h * k])
    }
    /// Screen rect (client px) of bar button `i` as last drawn. For tests/demos.
    #[doc(hidden)]
    pub fn debug_bar_button_rect(&self, i: usize) -> Option<[f32; 4]> {
        let b = self.s.bar.buttons.get(i)?;
        let k = self.s.scale;
        Some([b.x * k, b.y * k, b.w * k, b.h * k])
    }
    /// Screen rect (client px) of item `i` of the open Choice popup as last drawn. For tests/demos.
    #[doc(hidden)]
    pub fn debug_popup_item_rect(&self, i: usize) -> Option<[f32; 4]> {
        let p = self.s.popup.as_ref()?;
        let l = p.layout?;
        if i >= l.n {
            return None;
        }
        let r = l.item_rect(i, p.scroll);
        let k = self.s.scale;
        Some([r.x * k, r.y * k, r.w * k, r.h * k])
    }
    /// How many times a cached layer (sheet, stats, stopwatch) was re-rendered (diagnostics).
    #[doc(hidden)]
    pub fn debug_layer_renders(&self) -> u64 {
        self.g.layer_renders
    }
    /// Number of cached text layouts (diagnostics).
    #[doc(hidden)]
    pub fn debug_text_cache_len(&self) -> usize {
        self.g.cache_len()
    }
}

fn volume_of(sections: &[Section]) -> Option<f32> {
    sections.iter().flat_map(|s| s.rows.iter()).find_map(|r| match (&r.id, &r.control) {
        (SettingId::Volume, Control::Slider { value, .. }) => Some(*value),
        _ => None,
    })
}

/// Windows app theme: true when "Choose your app mode" is Dark (default true if unreadable).
pub fn system_dark_mode() -> bool {
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    use windows::core::w;
    let mut data: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut data as *mut u32 as *mut core::ffi::c_void),
            Some(&mut size),
        )
    };
    if r == ERROR_SUCCESS { data == 0 } else { true }
}

#[cfg(test)]
mod tests {
    #[test]
    fn ui_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<super::Ui>();
    }

    #[test]
    fn dark_mode_query_does_not_panic() {
        let _ = super::system_dark_mode();
    }
}
