//! Signal presence detection and the auto open/close state machine.
//!
//! The capture side computes a `FrameProbe` about 4 times per second (never for every frame):
//! a dense 160x90 luma sample (exact hash + mean/stddev, ~14k byte reads, ~20 µs) and a coarse
//! 32x18 quantized grid used to see whether the picture is changing.
//!
//! Open and close use deliberately different evidence. Measured on the UGREEN 15389: its "no
//! signal" screen is black with small yellow text (NOT uniform), it is bit-exact from frame to
//! frame, and right after the device opens the card emits a few black frames first.
//!
//! * **Present** (may open the viewer): frames flow, the picture is not uniform, is not a known
//!   "no signal" screen, and it is *alive*: it changed at least `min_changes` times within
//!   `alive_window_ns`, ignoring the first `settle_ns` after (re)opening. A console dashboard
//!   animates; a card's no-signal screen is a perfectly static digital image, so even an
//!   unknown no-signal screen can never open the viewer.
//! * **Lost** (may close the viewer after the grace period): no frames for `stall_ns`, device
//!   gone, the picture is exactly a known no-signal screen (dense exact hash: built in for this
//!   card, or learned in Settings), or it has been uniform for `uniform_lost_ns` (180 s, so a
//!   fade-to-black or a black loading screen never closes the viewer).
//! * **Unknown** otherwise (e.g. a paused game: static but real): neither opens nor closes.

pub const GRID_W: usize = 32;
pub const GRID_H: usize = 18;
pub const CELLS: usize = GRID_W * GRID_H;
/// Settle time after a *fresh* device open (PC boot, card replug, wake from sleep). Measured:
/// the UGREEN 15389 shows a changing picture for its first seconds after USB power-up, which
/// otherwise looks exactly like a console booting (it opened the viewer 2.6 s after a replug
/// with the console off). In-place mode switches keep the short `settle_ns`.
pub const FRESH_OPEN_SETTLE_NS: u64 = 8_000_000_000;
pub const DENSE_W: usize = 160;
pub const DENSE_H: usize = 90;

/// Exact fingerprints ("d" + 16 hex) of known cards' "no signal" screens, per capture mode.
/// Measured on this project's UGREEN 15389 (CM629). Users can add more via
/// Settings → Learn "no signal" screen (stored in config `auto.no_signal_fingerprints`).
pub const BUILTIN_NO_SIGNAL: &[&str] = &[
    "dbca8b701c6ec62f9", // UGREEN 15389, YUY2 1920x1080@60
    "db6be1fd6a20a9b1a", // UGREEN 15389, NV12 720x480@10 (watch mode)
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameProbe {
    /// Mean luma 0..255 (dense sample).
    pub mean: f32,
    /// Luma standard deviation (dense sample).
    pub stddev: f32,
    /// FNV-1a hash of the full-precision dense sample: identifies a bit-exact picture.
    pub exact: u64,
    /// Luma quantized to 4 bits per cell (0..15), row-major 32x18 (change detection).
    pub grid: [u8; CELLS],
    /// Fraction of dense samples below 12 / above 243: impossible in limited-range (16-235)
    /// video, so either one being noticeable means the source is full range.
    pub low_frac: f32,
    pub high_frac: f32,
}

impl Default for FrameProbe {
    fn default() -> Self {
        FrameProbe { mean: 0.0, stddev: 0.0, exact: 0, grid: [0; CELLS], low_frac: 0.0, high_frac: 0.0 }
    }
}

impl FrameProbe {
    /// Config string for this exact picture.
    pub fn fingerprint_str(&self) -> String {
        format!("d{:016x}", self.exact)
    }
}

/// Number of coarse cells whose quantized luma differs by 2 or more steps.
pub fn grid_distance(a: &[u8; CELLS], b: &[u8; CELLS]) -> usize {
    a.iter().zip(b.iter()).filter(|(x, y)| x.abs_diff(**y) >= 2).count()
}

fn parse_fingerprint(s: &str) -> Option<u64> {
    let h = s.trim().strip_prefix('d')?;
    if h.len() != 16 {
        return None;
    }
    u64::from_str_radix(h, 16).ok()
}

/// Generic probe over a luma sampler `f(x, y)`.
fn probe_with(width: usize, height: usize, f: impl Fn(usize, usize) -> u8) -> FrameProbe {
    let mut p = FrameProbe::default();
    if width == 0 || height == 0 {
        return p;
    }
    for gy in 0..GRID_H {
        let y = (gy * 2 + 1) * height / (GRID_H * 2);
        for gx in 0..GRID_W {
            let x = (gx * 2 + 1) * width / (GRID_W * 2);
            p.grid[gy * GRID_W + gx] = f(x, y) >> 4;
        }
    }
    let mut h: u64 = 0xcbf29ce484222325;
    let (mut sum, mut sum2, mut low, mut high) = (0u64, 0u64, 0u32, 0u32);
    for gy in 0..DENSE_H {
        let y = (gy * 2 + 1) * height / (DENSE_H * 2);
        for gx in 0..DENSE_W {
            let x = (gx * 2 + 1) * width / (DENSE_W * 2);
            let v = f(x, y);
            h ^= v as u64;
            h = h.wrapping_mul(0x100000001b3);
            sum += v as u64;
            sum2 += (v as u64) * (v as u64);
            low += (v < 12) as u32;
            high += (v > 243) as u32;
        }
    }
    let n = (DENSE_W * DENSE_H) as f64;
    let mean = sum as f64 / n;
    p.mean = mean as f32;
    p.stddev = (sum2 as f64 / n - mean * mean).max(0.0).sqrt() as f32;
    p.exact = h;
    p.low_frac = low as f32 / n as f32;
    p.high_frac = high as f32 / n as f32;
    p
}

/// Probe a packed 4:2:2 frame. `y_offset` is 0 for YUY2 (Y0 U Y1 V) and 1 for UYVY.
pub fn probe_packed422(data: &[u8], stride: usize, width: usize, height: usize, y_offset: usize) -> FrameProbe {
    probe_with(width, height, |x, y| data.get(y * stride + x * 2 + y_offset).copied().unwrap_or(0))
}

/// Probe a planar/semi-planar frame given its luma plane (NV12 Y plane, or any 8-bit luma).
pub fn probe_luma_plane(y_plane: &[u8], stride: usize, width: usize, height: usize) -> FrameProbe {
    probe_with(width, height, |x, y| y_plane.get(y * stride + x).copied().unwrap_or(0))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalState {
    /// Not enough evidence either way (just opened, or a static-but-real picture).
    Unknown,
    /// A live picture.
    Present,
    /// No usable picture: stalled, device gone, the card's "no signal" screen, or long uniform.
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
    /// Window in which `min_changes` picture changes must occur for the picture to be alive.
    pub alive_window_ns: u64,
    /// Present needs at least this many separate changes within `alive_window_ns`.
    pub min_changes: usize,
    /// Changes during the first moments after (re)opening are ignored (start-up frames).
    pub settle_ns: u64,
    /// Uniform this long counts as lost (fallback for unlearned flat no-signal screens).
    pub uniform_lost_ns: u64,
    /// A detailed static picture (dense luma stddev >= this) counts as a live signal once it has
    /// been there for `rich_static_ns` after settling: a still console dashboard or a paused game.
    /// Card "no signal" screens are mostly flat (the UGREEN's: black + small text, stddev ~10-15).
    pub rich_stddev: f32,
    pub rich_static_ns: u64,
    known: Vec<u64>,
    last_frame_ns: u64,
    last_probe: Option<FrameProbe>,
    change_times: [u64; 4],
    change_idx: usize,
    uniform_since_ns: Option<u64>,
    device_gone: bool,
    opened_ns: u64,
    full_range: bool,
}

impl SignalDetector {
    /// `known` = config strings ("d" + 16 hex). Other formats (older builds) are ignored.
    pub fn new(now_ns: u64, known: &[String]) -> SignalDetector {
        let mut k: Vec<u64> = BUILTIN_NO_SIGNAL.iter().filter_map(|s| parse_fingerprint(s)).collect();
        k.extend(known.iter().filter_map(|s| parse_fingerprint(s)));
        SignalDetector {
            stall_ns: 1_000_000_000,
            uniform_stddev: 3.0,
            alive_window_ns: 4_000_000_000,
            min_changes: 2,
            settle_ns: 1_500_000_000,
            uniform_lost_ns: 180_000_000_000,
            rich_stddev: 30.0,
            rich_static_ns: 3_000_000_000,
            known: k,
            last_frame_ns: 0,
            last_probe: None,
            change_times: [0; 4],
            change_idx: 0,
            uniform_since_ns: None,
            device_gone: false,
            opened_ns: now_ns,
            full_range: false,
        }
    }

    /// Detector for a freshly opened device: ignores the card's power-up picture for
    /// `FRESH_OPEN_SETTLE_NS` before anything can count as a live signal.
    pub fn new_fresh(now_ns: u64, known: &[String]) -> SignalDetector {
        let mut d = SignalDetector::new(now_ns, known);
        d.settle_ns = FRESH_OPEN_SETTLE_NS;
        d
    }

    /// Nanoseconds since this detector (stream) started.
    pub fn age_ns(&self, now_ns: u64) -> u64 {
        now_ns.saturating_sub(self.opened_ns)
    }

    /// Colour range for "Auto": true once a frame showed luma below 12 or above 243 on at least
    /// 0.2 % of the dense samples (impossible for limited-range video). Sticky for this stream.
    /// Measured: both a PC source and the Xbox reach Zero through the UGREEN 15389 in full range.
    pub fn full_range_detected(&self) -> bool {
        self.full_range
    }

    /// Call for every frame (cheap: one store).
    #[inline]
    pub fn on_frame(&mut self, now_ns: u64) {
        self.last_frame_ns = now_ns;
    }

    /// Call a few times per second with a probe of the newest frame.
    pub fn on_probe(&mut self, now_ns: u64, p: FrameProbe) {
        self.last_frame_ns = now_ns;
        if let Some(prev) = &self.last_probe {
            if grid_distance(&prev.grid, &p.grid) >= 2 && now_ns.saturating_sub(self.opened_ns) >= self.settle_ns {
                self.change_times[self.change_idx % self.change_times.len()] = now_ns;
                self.change_idx += 1;
            }
        }
        if p.low_frac >= 0.002 || p.high_frac >= 0.002 {
            self.full_range = true;
        }
        if p.stddev < self.uniform_stddev {
            self.uniform_since_ns.get_or_insert(now_ns);
        } else {
            self.uniform_since_ns = None;
        }
        self.last_probe = Some(p);
    }

    pub fn on_device_gone(&mut self) {
        self.device_gone = true;
    }

    /// Remember `p` as a "no signal" picture. Returns the string to store in the config.
    pub fn learn_no_signal(&mut self, p: &FrameProbe) -> String {
        if !self.known.contains(&p.exact) {
            self.known.push(p.exact);
        }
        p.fingerprint_str()
    }

    pub fn matches_known(&self, p: &FrameProbe) -> bool {
        self.known.contains(&p.exact)
    }

    pub fn last_probe(&self) -> Option<FrameProbe> {
        self.last_probe
    }

    /// The picture changed at least `min_changes` times within `alive_window_ns` (moving content).
    pub fn is_changing(&self, now_ns: u64) -> bool {
        self.change_times.iter().filter(|&&t| t != 0 && now_ns.saturating_sub(t) <= self.alive_window_ns).count() >= self.min_changes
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
        let Some(p) = &self.last_probe else { return (SignalState::Unknown, None) };
        if self.matches_known(p) {
            return (SignalState::Lost, Some(LossReason::NoSignalScreen));
        }
        if let Some(since) = self.uniform_since_ns {
            if now_ns.saturating_sub(since) >= self.uniform_lost_ns {
                return (SignalState::Lost, Some(LossReason::Uniform));
            }
            return (SignalState::Unknown, None);
        }
        if self.is_changing(now_ns) {
            return (SignalState::Present, None);
        }
        if p.stddev >= self.rich_stddev && now_ns.saturating_sub(self.opened_ns) >= self.settle_ns + self.rich_static_ns {
            return (SignalState::Present, None);
        }
        (SignalState::Unknown, None)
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
///   hand with the console off does not immediately close it again). `Unknown` (a paused,
///   static picture) never closes the viewer and resets the loss timer.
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

    /// The viewer was opened *because* a signal was detected: it may auto-close as soon as the
    /// signal is lost (the "seen a signal" protection only exists for manual opens).
    pub fn mark_signal_seen(&mut self) {
        self.seen_signal_this_session = true;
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
            SignalState::Unknown => {
                self.lost_since = None;
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const S: u64 = 1_000_000_000;
    const MS: u64 = 1_000_000;

    fn frame_with_text(w: usize, h: usize, text_on: bool, shift: usize) -> Vec<u8> {
        // YUY2: black (16) with a bright block ("text") in the middle; `shift` moves content.
        let mut buf = vec![0u8; w * 2 * h];
        for y in 0..h {
            for x in 0..w {
                let i = y * w * 2 + x * 2;
                let in_text = text_on && x > w * 9 / 20 + shift && x < w * 11 / 20 + shift && y > h * 9 / 20 && y < h * 11 / 20;
                buf[i] = if in_text { 200 } else { 16 };
                buf[i + 1] = 128;
            }
        }
        buf
    }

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
    fn auto_opened_viewer_closes_without_seeing_signal_again() {
        let mut a = AutoLauncher::new(true, 3.0);
        a.set_viewer_open(true);
        a.mark_signal_seen();
        assert_eq!(a.update(0, SignalState::Lost), None);
        assert_eq!(a.update(3 * S + 1, SignalState::Lost), Some(AutoEvent::CloseViewer));
    }

    #[test]
    fn fresh_open_ignores_power_up_animation() {
        let (w, h) = (640, 360);
        let mut d = SignalDetector::new_fresh(0, &[]);
        let a = frame_with_text(w, h, true, 0);
        let b = frame_with_text(w, h, true, w / 8);
        for i in 0..28u64 {
            let f = if i % 2 == 0 { &a } else { &b };
            d.on_probe(i * 250 * MS, probe_packed422(f, w * 2, w, h, 0));
            assert_ne!(d.state(i * 250 * MS).0, SignalState::Present, "power-up animation at {} ms", i * 250);
        }
        for i in 34..40u64 {
            let f = if i % 2 == 0 { &a } else { &b };
            d.on_probe(i * 250 * MS, probe_packed422(f, w * 2, w, h, 0));
        }
        assert_eq!(d.state(40 * 250 * MS).0, SignalState::Present);
    }

    #[test]
    fn manual_open_without_signal_stays() {
        let mut a = AutoLauncher::new(true, 3.0);
        a.set_viewer_open(true);
        assert_eq!(a.update(0, SignalState::Lost), None);
        assert_eq!(a.update(10 * S, SignalState::Lost), None);
    }

    #[test]
    fn static_unknown_screen_never_opens_but_animation_does() {
        let (w, h) = (640, 360);
        let mut d = SignalDetector::new(0, &[]);
        let black = vec![16u8; w * 2 * h];
        let still = frame_with_text(w, h, true, 0);
        let moved = frame_with_text(w, h, true, w / 8);
        // Start-up glitch inside the settle time: black frame, then the steady screen.
        d.on_probe(100 * MS, probe_packed422(&black, w * 2, w, h, 0));
        for i in 1..20u64 {
            d.on_probe(i * 250 * MS, probe_packed422(&still, w * 2, w, h, 0));
            assert_ne!(d.state(i * 250 * MS).0, SignalState::Present, "static no-signal screen must not count as present");
        }
        // One change is not enough...
        d.on_probe(5000 * MS, probe_packed422(&moved, w * 2, w, h, 0));
        assert_ne!(d.state(5000 * MS).0, SignalState::Present);
        // ...two are (an animating dashboard).
        d.on_probe(5250 * MS, probe_packed422(&still, w * 2, w, h, 0));
        assert_eq!(d.state(5250 * MS).0, SignalState::Present);
        // Then static (paused game): Unknown after the alive window, never Lost.
        d.on_probe(11 * S, probe_packed422(&still, w * 2, w, h, 0));
        assert_eq!(d.state(11 * S).0, SignalState::Unknown);
    }

    #[test]
    fn learned_exact_screen_is_lost_but_near_misses_are_not() {
        let (w, h) = (1920, 1080);
        let mut d = SignalDetector::new(0, &[]);
        let ns = frame_with_text(w, h, true, 0);
        let p = probe_packed422(&ns, w * 2, w, h, 0);
        let s = d.learn_no_signal(&p);
        assert!(s.starts_with('d') && s.len() == 17);
        let mut d2 = SignalDetector::new(0, &[s]);
        d2.on_probe(S, p);
        assert_eq!(d2.state(S), (SignalState::Lost, Some(LossReason::NoSignalScreen)));
        // A pure black frame and a slightly different picture must NOT match.
        let black = vec![16u8; w * 2 * h];
        assert!(!d2.matches_known(&probe_packed422(&black, w * 2, w, h, 0)));
        let mut near = ns.clone();
        near[(h / 2) * w * 2 + (w / 2) * 2] = 201;
        assert!(!d2.matches_known(&probe_packed422(&near, w * 2, w, h, 0)) || {
            // the tweak may fall between dense samples; tweak a sampled pixel instead
            let x = (2 * 80 + 1) * w / (DENSE_W * 2);
            let y = (2 * 45 + 1) * h / (DENSE_H * 2);
            let mut n2 = ns.clone();
            n2[y * w * 2 + x * 2] = 199;
            !d2.matches_known(&probe_packed422(&n2, w * 2, w, h, 0))
        });
    }

    #[test]
    fn rich_static_picture_is_present_after_a_few_seconds() {
        let (w, h) = (640, 360);
        let mut d = SignalDetector::new(0, &[]);
        // A detailed still picture (stripes): Unknown at first, Present after settle + 3 s.
        let mut buf = vec![0u8; w * 2 * h];
        for y in 0..h {
            for x in 0..w {
                buf[y * w * 2 + x * 2] = if (x / 40 + y / 40) % 2 == 0 { 30 } else { 200 };
                buf[y * w * 2 + x * 2 + 1] = 128;
            }
        }
        let p = probe_packed422(&buf, w * 2, w, h, 0);
        assert!(p.stddev > 30.0);
        d.on_probe(2 * S, p);
        assert_eq!(d.state(2 * S).0, SignalState::Unknown);
        d.on_probe(5 * S, p);
        assert_eq!(d.state(5 * S).0, SignalState::Present);
        assert!(!d.is_changing(5 * S));
        // The small-text no-signal style screen stays below the threshold.
        let ns = probe_packed422(&frame_with_text(w, h, true, 0), w * 2, w, h, 0);
        assert!(ns.stddev < 30.0, "{}", ns.stddev);
    }

    #[test]
    fn detects_full_range() {
        let (w, h) = (640, 360);
        let mut d = SignalDetector::new(0, &[]);
        d.on_probe(S, probe_packed422(&frame_with_text(w, h, true, 0), w * 2, w, h, 0)); // 16..200: limited
        assert!(!d.full_range_detected());
        let mut buf = frame_with_text(w, h, true, 0);
        for i in (0..buf.len() / 4).step_by(2) {
            buf[i] = 2; // a dark area below 16
        }
        d.on_probe(2 * S, probe_packed422(&buf, w * 2, w, h, 0));
        assert!(d.full_range_detected());
    }

    #[test]
    fn uniform_only_lost_after_long_time_and_stall_is_lost() {
        let mut d = SignalDetector::new(0, &[]);
        let buf = vec![16u8; 640 * 2 * 360];
        let p = probe_packed422(&buf, 640 * 2, 640, 360, 0);
        d.on_probe(S, p);
        assert_eq!(d.state(S).0, SignalState::Unknown); // fade to black: no decision
        d.on_probe(60 * S, p);
        assert_eq!(d.state(60 * S).0, SignalState::Unknown); // long black loading screen: still no decision
        d.on_probe(182 * S, p);
        assert_eq!(d.state(182 * S), (SignalState::Lost, Some(LossReason::Uniform)));
        assert_eq!(d.state(184 * S).1, Some(LossReason::Stall));
    }
}
