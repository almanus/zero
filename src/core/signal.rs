//! Signal presence detection and the auto open/close state machine.
//!
//! The capture side computes a tiny `FrameProbe` (a 32x18 luma grid, ~600 byte reads) for
//! roughly 4 frames per second, never for every frame, so this costs nothing measurable.
//! Signal is considered lost when any of these hold:
//!   * no frames for `stall_ms` (card stops streaming, device unplugged),
//!   * the frame is uniform (flat black/blue "no signal" screens),
//!   * the frame matches a learned fingerprint of this card's "no signal" screen.
//! A merely *static* frame is never treated as lost (a paused game is static).

pub const GRID_W: usize = 32;
pub const GRID_H: usize = 18;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameProbe {
    /// Mean luma 0..255.
    pub mean: f32,
    /// Luma standard deviation over the grid.
    pub stddev: f32,
    /// Hash of the coarsely quantized grid (stable across tiny noise).
    pub fingerprint: u64,
}

fn finish(samples: &[u8; GRID_W * GRID_H]) -> FrameProbe {
    let n = samples.len() as f32;
    let mean = samples.iter().map(|&v| v as f32).sum::<f32>() / n;
    let var = samples.iter().map(|&v| (v as f32 - mean).powi(2)).sum::<f32>() / n;
    // FNV-1a over 4-bit quantized luma.
    let mut h: u64 = 0xcbf29ce484222325;
    for &v in samples.iter() {
        h ^= (v >> 4) as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    FrameProbe { mean, stddev: var.sqrt(), fingerprint: h }
}

/// Probe a packed 4:2:2 frame. `y_offset` is 0 for YUY2 (Y0 U Y1 V) and 1 for UYVY.
pub fn probe_packed422(data: &[u8], stride: usize, width: usize, height: usize, y_offset: usize) -> FrameProbe {
    let mut s = [0u8; GRID_W * GRID_H];
    if width == 0 || height == 0 {
        return finish(&s);
    }
    for gy in 0..GRID_H {
        let y = (gy * 2 + 1) * height / (GRID_H * 2);
        for gx in 0..GRID_W {
            let x = (gx * 2 + 1) * width / (GRID_W * 2);
            let idx = y * stride + x * 2 + y_offset;
            s[gy * GRID_W + gx] = data.get(idx).copied().unwrap_or(0);
        }
    }
    finish(&s)
}

/// Probe a planar/semi-planar frame given its luma plane (NV12 Y plane, or any 8-bit luma).
pub fn probe_luma_plane(y_plane: &[u8], stride: usize, width: usize, height: usize) -> FrameProbe {
    let mut s = [0u8; GRID_W * GRID_H];
    if width == 0 || height == 0 {
        return finish(&s);
    }
    for gy in 0..GRID_H {
        let y = (gy * 2 + 1) * height / (GRID_H * 2);
        for gx in 0..GRID_W {
            let x = (gx * 2 + 1) * width / (GRID_W * 2);
            s[gy * GRID_W + gx] = y_plane.get(y * stride + x).copied().unwrap_or(0);
        }
    }
    finish(&s)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalState {
    /// No information yet (just opened).
    Unknown,
    Present,
    /// No usable picture: stalled, uniform or the card's "no signal" screen.
    Lost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LossReason {
    Stall,
    Uniform,
    NoSignalScreen,
    DeviceGone,
}

pub struct SignalDetector {
    pub stall_ns: u64,
    pub uniform_stddev: f32,
    known_no_signal: Vec<u64>,
    last_frame_ns: u64,
    last_probe: Option<FrameProbe>,
    device_gone: bool,
    opened_ns: u64,
}

impl SignalDetector {
    pub fn new(now_ns: u64, fingerprints_hex: &[String]) -> SignalDetector {
        SignalDetector {
            stall_ns: 1_000_000_000,
            uniform_stddev: 3.0,
            known_no_signal: fingerprints_hex.iter().filter_map(|s| u64::from_str_radix(s, 16).ok()).collect(),
            last_frame_ns: 0,
            last_probe: None,
            device_gone: false,
            opened_ns: now_ns,
        }
    }

    /// Call for every frame (cheap: one store).
    #[inline]
    pub fn on_frame(&mut self, now_ns: u64) {
        self.last_frame_ns = now_ns;
    }

    /// Call a few times per second with a probe of the newest frame.
    pub fn on_probe(&mut self, now_ns: u64, p: FrameProbe) {
        self.last_frame_ns = now_ns;
        self.last_probe = Some(p);
    }

    pub fn on_device_gone(&mut self) {
        self.device_gone = true;
    }

    pub fn learn_no_signal(&mut self, fp: u64) -> String {
        if !self.known_no_signal.contains(&fp) {
            self.known_no_signal.push(fp);
        }
        format!("{fp:016x}")
    }

    pub fn last_probe(&self) -> Option<FrameProbe> {
        self.last_probe
    }

    pub fn state(&self, now_ns: u64) -> (SignalState, Option<LossReason>) {
        if self.device_gone {
            return (SignalState::Lost, Some(LossReason::DeviceGone));
        }
        if self.last_frame_ns == 0 {
            // Give the device 1.5 s to deliver a first frame before calling it a stall.
            if now_ns.saturating_sub(self.opened_ns) > self.stall_ns + 500_000_000 {
                return (SignalState::Lost, Some(LossReason::Stall));
            }
            return (SignalState::Unknown, None);
        }
        if now_ns.saturating_sub(self.last_frame_ns) > self.stall_ns {
            return (SignalState::Lost, Some(LossReason::Stall));
        }
        match self.last_probe {
            None => (SignalState::Unknown, None),
            Some(p) if self.known_no_signal.contains(&p.fingerprint) => (SignalState::Lost, Some(LossReason::NoSignalScreen)),
            Some(p) if p.stddev < self.uniform_stddev => (SignalState::Lost, Some(LossReason::Uniform)),
            Some(_) => (SignalState::Present, None),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoEvent {
    OpenViewer,
    CloseViewer,
}

/// Auto open/close policy with a grace period.
///
/// * Watching (viewer closed): open as soon as the signal is `Present`.
/// * Viewer open: close only after the signal has been continuously `Lost` for `grace_ns`,
///   and only if a signal was seen during this viewer session (so opening the viewer by
///   hand with the console off does not immediately close it again).
pub struct AutoLauncher {
    pub enabled: bool,
    pub paused: bool,
    pub grace_ns: u64,
    viewer_open: bool,
    seen_signal_this_session: bool,
    lost_since: Option<u64>,
}

impl AutoLauncher {
    pub fn new(enabled: bool, grace_secs: f32) -> AutoLauncher {
        AutoLauncher {
            enabled,
            paused: false,
            grace_ns: (grace_secs.max(0.0) as f64 * 1e9) as u64,
            viewer_open: false,
            seen_signal_this_session: false,
            lost_since: None,
        }
    }

    pub fn set_viewer_open(&mut self, open: bool) {
        if open != self.viewer_open {
            self.viewer_open = open;
            self.seen_signal_this_session = false;
            self.lost_since = None;
        }
    }

    pub fn viewer_open(&self) -> bool {
        self.viewer_open
    }

    /// Feed the current signal state; returns an event when the viewer should open/close.
    pub fn update(&mut self, now_ns: u64, state: SignalState) -> Option<AutoEvent> {
        let active = self.enabled && !self.paused;
        match state {
            SignalState::Present => {
                self.lost_since = None;
                if self.viewer_open {
                    self.seen_signal_this_session = true;
                    None
                } else if active {
                    Some(AutoEvent::OpenViewer)
                } else {
                    None
                }
            }
            SignalState::Lost => {
                let since = *self.lost_since.get_or_insert(now_ns);
                if self.viewer_open && active && self.seen_signal_this_session && now_ns.saturating_sub(since) >= self.grace_ns {
                    Some(AutoEvent::CloseViewer)
                } else {
                    None
                }
            }
            SignalState::Unknown => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const S: u64 = 1_000_000_000;
    #[test]
    fn grace_period() {
        let mut a = AutoLauncher::new(true, 3.0);
        assert_eq!(a.update(0, SignalState::Present), Some(AutoEvent::OpenViewer));
        a.set_viewer_open(true);
        assert_eq!(a.update(S, SignalState::Present), None);
        assert_eq!(a.update(2 * S, SignalState::Lost), None);
        assert_eq!(a.update(4 * S, SignalState::Lost), None);
        // signal back within grace: no close
        assert_eq!(a.update(4 * S + 1, SignalState::Present), None);
        assert_eq!(a.update(5 * S, SignalState::Lost), None);
        assert_eq!(a.update(8 * S + 1, SignalState::Lost), Some(AutoEvent::CloseViewer));
    }
    #[test]
    fn manual_open_without_signal_stays() {
        let mut a = AutoLauncher::new(true, 3.0);
        a.set_viewer_open(true);
        assert_eq!(a.update(0, SignalState::Lost), None);
        assert_eq!(a.update(10 * S, SignalState::Lost), None);
    }
    #[test]
    fn uniform_is_lost() {
        let mut d = SignalDetector::new(0, &[]);
        let buf = vec![16u8; 1920 * 2 * 1080];
        d.on_probe(S, probe_packed422(&buf, 1920 * 2, 1920, 1080, 0));
        assert_eq!(d.state(S).0, SignalState::Lost);
        assert_eq!(d.state(3 * S).1, Some(LossReason::Stall));
    }
}
