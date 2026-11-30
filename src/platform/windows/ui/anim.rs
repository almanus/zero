//! Tiny animation helpers. Everything is a pure function of timestamps so the `&self`
//! queries (`wants_draw`, `is_animating`, `cursor_visible`) can evaluate state at any time.

pub const MS: u64 = 1_000_000;

#[inline]
pub fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t) * (1.0 - t) * (1.0 - t)
}

#[inline]
pub fn ease_in_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 { 4.0 * t * t * t } else { 1.0 - (-2.0 * t + 2.0).powi(3) / 2.0 }
}

/// Linear progress of `now` through `[start, start + dur]`, clamped to 0..1.
#[inline]
pub fn progress(now: u64, start: u64, dur: u64) -> f32 {
    if dur == 0 {
        return 1.0;
    }
    (now.saturating_sub(start) as f64 / dur as f64).min(1.0) as f32
}

#[inline]
pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// A linear 0..1 parameter that moves toward 1 (on) or 0 (off) at a constant rate.
/// Reversing mid-way continues from the current value, so nothing ever jumps.
#[derive(Clone, Copy, Debug)]
pub struct Fade {
    on: bool,
    t0: f32,
    start: u64,
    dur: u64,
}

impl Fade {
    pub const fn new(dur_ms: u64) -> Fade {
        Fade { on: false, t0: 0.0, start: 0, dur: dur_ms * MS }
    }
    pub fn t(&self, now: u64) -> f32 {
        let p = progress(now, self.start, self.dur);
        if self.on { (self.t0 + p).min(1.0) } else { (self.t0 - p).max(0.0) }
    }
    pub fn set(&mut self, on: bool, now: u64) {
        if on != self.on {
            self.t0 = self.t(now);
            self.on = on;
            self.start = now;
        }
    }
    pub fn animating(&self, now: u64) -> bool {
        let t = self.t(now);
        if self.on { t < 1.0 } else { t > 0.0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn easing_endpoints() {
        assert_eq!(ease_out(0.0), 0.0);
        assert_eq!(ease_out(1.0), 1.0);
        assert!(ease_out(0.5) > 0.5);
        assert_eq!(ease_in_out(0.0), 0.0);
        assert_eq!(ease_in_out(1.0), 1.0);
    }

    #[test]
    fn fade_reverses_smoothly() {
        let mut f = Fade::new(100);
        assert_eq!(f.t(0), 0.0);
        f.set(true, 1000 * MS);
        assert!((f.t(1050 * MS) - 0.5).abs() < 1e-3);
        f.set(false, 1050 * MS);
        assert!((f.t(1050 * MS) - 0.5).abs() < 1e-3);
        assert!((f.t(1075 * MS) - 0.25).abs() < 1e-3);
        assert_eq!(f.t(2000 * MS), 0.0);
        assert!(!f.animating(2000 * MS));
    }
}
