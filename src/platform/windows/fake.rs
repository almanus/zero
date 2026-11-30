//! Developer-only synthetic capture source (`ZERO_FAKE_SOURCE=1`): 1920x1080 YUY2 at 60 fps
//! with a moving bar, delivered through the same sink as Media Foundation frames. Lets the
//! viewer's present path (fps, pipeline latency, presentation mode, soak) be tested without
//! a console. Never used unless the environment variable is set.
use super::capture::{Frame, FrameInfo};
use crate::core::clock;
use crate::core::modes::{PixelFormat, VideoMode};
use crate::core::signal::probe_packed422;
use crate::platform::CaptureSink;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub fn enabled() -> bool {
    std::env::var_os("ZERO_FAKE_SOURCE").is_some_and(|v| v != "0")
}

pub fn mode() -> VideoMode {
    VideoMode { width: 1920, height: 1080, fps_num: 60, fps_den: 1, format: PixelFormat::Yuy2, native_index: 0 }
}

pub struct FakeSource {
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl FakeSource {
    pub fn start(sink: Arc<CaptureSink<Frame>>) -> FakeSource {
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let m = mode();
        sink.stats.reset(m.frame_interval_ns());
        let join = std::thread::Builder::new()
            .name("zero-fake-source".into())
            .spawn(move || {
                let _timer = super::util::TimerResolution::one_ms();
                let (w, h) = (m.width as usize, m.height as usize);
                let info = FrameInfo { format: PixelFormat::Yuy2, width: m.width, height: m.height, alloc_height: m.height, stride: 0 };
                let mut buf = vec![0u8; w * 2 * h];
                let interval = m.frame_interval_ns();
                let t0 = clock::now_ns();
                let mut n: u64 = 0;
                while !s2.load(Ordering::Acquire) {
                    n += 1;
                    let due = t0 + n * interval;
                    while clock::now_ns() + 1_500_000 < due {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    while clock::now_ns() < due {
                        std::hint::spin_loop();
                    }
                    // Grey ramp background + a white bar moving 16 px per frame.
                    let bar = (n as usize * 16) % w;
                    for y in 0..h {
                        let row = &mut buf[y * w * 2..(y + 1) * w * 2];
                        for x in (0..w).step_by(2) {
                            let luma = if x.abs_diff(bar) < 24 { 235 } else { 16 + ((x + y) * 160 / (w + h)) as u8 };
                            row[x * 2..x * 2 + 4].copy_from_slice(&[luma, 128, luma, 128]);
                        }
                    }
                    let Ok(mut f) = Frame::synthetic(info, &buf) else { continue };
                    let now = clock::now_ns();
                    f.arrival_ns = now;
                    f.seq = n;
                    if n % 15 == 1 {
                        let p = probe_packed422(&buf, w * 2, w, h, 0);
                        if let Ok(mut d) = sink.signal.try_lock() {
                            d.on_probe(now, p);
                        }
                    } else if let Ok(mut d) = sink.signal.try_lock() {
                        d.on_frame(now);
                    }
                    let replaced = sink.mailbox.put(f);
                    sink.stats.on_arrival(now, replaced);
                    (sink.wake)();
                }
            })
            .ok();
        FakeSource { stop, join }
    }
}

impl Drop for FakeSource {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}
