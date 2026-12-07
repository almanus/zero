# LATENCY.md

What was tried and what it measured. Test rig: Windows 11 (build 26300), i5-11400, RTX 3060 Ti,
2560×1440 @ 165 Hz monitor, UGREEN 15389 (CM629) USB 3 capture card, Xbox Series console. All numbers
come from release builds unless noted.

## What the numbers mean

* **Pipeline**: from the capture callback receiving a frame to `Present()` returning. This is Zero's own
  software time: upload, shader, optional UI and present call.
* **OS capture**: from the driver's timestamp on the frame (taken at the *start* of the frame) to
  Zero's callback. It includes the USB transfer of the whole frame and the Windows capture stack
  (Frame Server). The card provides no `DeviceReferenceSystemTime`, so the time spent inside the card itself
  cannot be seen from software.
* **Glass-to-glass**: from the console's pixel leaving the HDMI port to light on your monitor. This needs a
  camera; see the end of this file.

## Real capture latency: HDMI loopback (measured, `Zero --loopback`)

The PC's HDMI output was connected to the card instead of the console. Zero flipped a window on
that output between black and white right after vblank (tearing, 1080p60) and timed the first
captured frame showing the change: **HDMI frame start → complete frame in Zero** (card + USB +
Windows capture stack). 60–150 transitions per mode, 0 missed.

| Mode | Median | Range seen |
|---|---|---|
| **YUY2 1920×1080 @ 60** (default) | **42–48 ms** | 33–50 ms |
| NV12 1920×1080 @ 60 | ~2 ms slower than YUY2 when interleaved (adjacent blocks), rare spikes to 136 ms | 34–51 ms |
| MJPEG 1920×1080 @ 60 | 47.6 ms | 45–50 ms |
| YUY2 1280×720 @ 60 | +0.7 ms vs 1080p (interleaved), i.e. no gain | 43–48 ms |
| YUY2 2560×1440 @ 30 | 68.8 ms | 52–72 ms |

What this shows:
* **The card takes 2–3 frames.** Minimum ~33 ms (2 frames), maximum ~50 ms (3 frames). Software can't change this.
* **The card re-clocks the video.** Its output frame clock runs freely instead of locking to the HDMI input. The
  offset between the two clocks drifts by one frame about every 100 s, so latency slowly cycles 33 → 50 ms, and once per cycle a
  frame is dropped or repeated. This explains the 18 drop/late events in the 30-minute soak (1800 s / 100 s).
  Separate runs of the same mode differed by up to 12 ms for this reason, so modes were compared *interleaved* in one session.
* **The mode barely matters.** YUY2 is the best by about 2 ms, NV12 has rare large spikes, MJPEG gains nothing, and a
  lower resolution doesn't help. YUY2 1080p60 stays the default, and that choice is now verified.

**Compared with plugging the console straight into the monitor:** a direct monitor shows each line as it
arrives (screen centre ≈ 8.3 ms after frame start). Through the card and Zero, the whole frame appears at
once: latency + ~1.2 ms (Zero) + ~3 ms average scan-out at 165 Hz. So the screen centre is about
**38 ms later on average (≈ 29–46 ms)** than a direct connection. Of that, Zero itself is ~1–2 ms;
the rest is the capture card. A lower-latency path needs different hardware (a card with HDMI
passthrough, or an HDMI splitter to the monitor for playing).

## Colour accuracy (loopback, measured)

Colour bars at 100 % and 75 %, plus a 16-step grey ramp, were sent from the PC, captured through the card, and converted
by Zero's real shader:

| Zero colour range | Grey ramp (0, 17 … 255) | Colours |
|---|---|---|
| Limited (old "Auto") | crushed: 17 → 1, 238 → 255 | 75 % bars 6–13 too bright |
| Full | **exact (0 error)** | within 4/255 |
| **Auto (new: detects range)** | **exact (0 error)** | within 4/255 |

The card delivers **full-range** video (black 0, white 255). The Xbox frame captured earlier also contained
luma below 16, which limited-range video can't contain. The old "Auto" assumed limited range and was crushing shadows
(10 % of the Xbox dashboard was pinned to pure black). Auto now switches to full range as soon as ≥ 0.2 %
of the probe's samples fall below 12 or above 243, and stays full for the session. The stats overlay shows the
detected range.

Verified on the live Xbox dashboard afterwards: pure-black pixels **10.5 % → 0.06 %**, clipped whites
**1.59 % → 0.07 %**, darkest 5 % of the picture at level 16 instead of 0 (shadow detail back).

## Capture mode comparison (measured, `Zero --bench 10 --mode KEY`)

| Mode | fps | Frame jitter (sd) | OS capture | Lock + copy | CPU (1 core) |
|---|---|---|---|---|---|
| **YUY2 1920×1080 @ 60** (default) | 60.01 | **0.36 ms** | 16.6 ms | 0.43 ms | 4.5 % |
| NV12 1920×1080 @ 60 | 60.02 | 0.73 ms | 16.7 ms | 0.23 ms | 3.4 % |
| MJPEG 1920×1080 @ 60 | 60.01 | 0.96 ms | 17.6 ms | 0.34 ms | **49 %** |
| YUY2 2560×1440 @ 30 | 30.01 | 0.30 ms | 33.1 ms | 0.78 ms | 4.4 % |

Conclusions (software timestamps; see the loopback section above for the real end-to-end numbers):
* **OS capture ≈ one frame period in every mode.** The card streams each frame over USB at the frame
  rate, so the frame is complete one frame interval after it starts. NV12 (fewer bytes) is **not**
  faster: the card paces the transfer, not the USB bandwidth.
* **YUY2 has the lowest and steadiest timing** and stays the default. NV12 saves 0.2 ms of copying but has
  twice the jitter. MJPEG costs about 1 ms more and half a CPU core (decoder). 1440p30 doubles the latency
  (33 ms frames).
* Conditions: release build on the card's 60 fps output; an earlier debug run with a live Xbox picture gave
  matching per-mode figures.

## Zero's own pipeline

| Measurement | Result |
|---|---|
| Arrival → `Present()` returned, 60 s soak, 480×270 window (DWM composed) | **1.1–1.8 ms avg**, p99 ≤ 3.6 ms |
| Same, fullscreen 2560×1440 (synthetic 60 fps source) | ~1.4 ms avg, PresentMode = **independent flip** |
| Upload (Map `WRITE_DISCARD` + memcpy of 4 MB YUY2) | 0.6 ms CPU |
| `UpdateSubresource` instead of Map (tried) | same CPU, `Present()` 0.8–1.0 ms vs 0.7 ms → **rejected** |
| Frames in / out | 60.0 / 60.0, 2 drops at start-up only |
| Frame queues | none: single-slot mailbox, 1 `ReadSample` in flight, swap chain max latency 1 |
| Present mode default | flip-discard, 2 buffers, `Present(0, ALLOW_TEARING)` the moment a frame arrives |
| UI cost while playing (bar hidden) | **0** (Direct2D is not touched) |
| UI cost with the bar visible / settings open | 0.2–0.7 ms / ~1.0 ms CPU, only while the mouse moves |
| VSync mode | works (60/60); adds up to one 165 Hz refresh (≤ 6 ms) of waiting, not visible in "pipeline" |

### Hot-path change log (before → after)

| Change | Before | After |
|---|---|---|
| Signal probe (dense 160×90 luma hash, needed to recognise the card's "No Signal" screen) moved from *before* publishing the frame to *after* waking the renderer | +58 µs median (125 µs max) on every 15th frame | **0 µs** on the published frame |
| Device churn on watcher↔viewer switch (was: close + reopen, Windows camera toast each time) | 2 opens per cycle | **1 open per session**, in-place media-type switch (0.3–0.8 s) |

## Background agent (auto open/close)

| Measurement | Result |
|---|---|
| Watcher CPU (card open at NV12 720×480 @ 10 fps) | 0.42 % of one core, 16.5 MB RAM |
| Console off, 25 min, card showing its "No Signal" screen | **0 false opens** |
| Watch mode → viewer mode switch (no device reopen) | 0.32 s |
| Console turned off with the viewer open (live) | **closed 3.0 s after No Signal**, card kept open, switched to watch mode in 21 ms |
| Console turned on again (live) | **viewer reopened automatically** (switch to 1080p60 in 0.54 s, still the same single device open) |
| Console already on, motionless dashboard | opened after 4.7 s (detailed still picture counts as live after 3 s) |
| Card USB unplugged while viewing (live) | disconnect detected at once, no webcam fallback, viewer closed after the grace period, retries with backoff |
| Card plugged back in (live) | recovered automatically: device reopened, viewer reopened on signal (took 16 s, then 15 s on a re-test because the unplugged card was only looked for every 2/4/8 s — now it is looked for every second while unplugged (device list only, no camera toast) and an open that fails right after re-enumeration is retried after 1 s) |
| Card plugged back in, final build (live) | **device found and streaming ~1 s after replugging**; the viewer now closes 3 s after an unplug (as for console off) and the watcher reopens it on replug |

## Audio

| Measurement | Result |
|---|---|
| Periods available (card and all outputs on this PC) | 480 frames = 10 ms only (drivers offer nothing smaller) |
| Path | capture 10 ms + ring 5.5 ms (1 ms safety margin) + render 10 ms ≈ **25 ms** of buffering |
| 135 s soak | 0 underruns, 0 overruns, 0 ppm drift (48000.7 Hz in and out) |
| A/V | Audio arrives roughly with the video. Use **Settings → Audio delay** (0–200 ms) to fine-tune against the stopwatch below |

## 30-minute soak (live Xbox, release, 1800 s, 179 samples of 10 s)

| Metric | First 5 min | Last 5 min | Whole run |
|---|---|---|---|
| fps in / out | 60.00 / 60.00 | 59.98 / 59.94 | min 59.2 / 58.3 (one window) |
| Pipeline avg (arrival → Present) | 1.38 ms | 1.16 ms | 0.77–1.96 ms |
| Pipeline p99 | 3.25 ms | 1.93 ms | 3 windows with a single slow frame (6.2, 16.3, 6.7 ms) |
| OS capture | 16.48 ms | 16.41 ms | 16.34–16.73 ms |
| Upload | 0.43 ms | 0.41 ms | 0.36–0.75 ms |
| Arrival jitter (sd) | 0.23 ms | 0.27 ms | ≤ 0.27 ms except the same 2 windows |
| Working set | 67 MB | 77 MB | one step +10 MB at ~5 min (UI resources, during use), then flat 77.1 MB for 20 min |
| Dropped / late frames | | | 12 / 6 of ~108,000 (0.011 %) |
| Presentation | | | hardware overlay (MPO) 89 % of windows, DWM-composed 11 % (when other windows overlapped) |

No latency drift (pipeline went *down* slightly), no memory growth after warm-up, no capture
hiccups beyond a handful of single frames. The user played during part of the run.

## Glass-to-glass (your camera)

The loopback above measured the card precisely. Console frame start → light at the screen centre
is therefore about **47 ms + panel response** through Zero, against about 8 ms + panel response for a direct connection.
To check the whole chain yourself with a camera:

1. **Stopwatch overlay (F9).** Zero draws a millisecond clock plus two rows of 10 cells (10 ms and 100 ms steps)
   in its own frame, so every frame of a 240 fps slow-motion video shows exactly what Zero presented when.
2. **Reference display.** The card has no HDMI passthrough, so put an HDMI splitter in front of it and feed a TV
   or monitor with game mode on. Play something with a running timer on the Xbox (an online stopwatch page in
   Microsoft Edge on Xbox works) and film both screens side by side in slow motion. Latency = the reference
   screen's time minus Zero's time, averaged over 10 frames. Subtract the TV's own known input lag if you have it.
3. **Without a splitter:** film the controller and Zero together at 240 fps and press a button on a menu that
   reacts instantly. That gives button-to-light for the whole chain; repeat with the console plugged straight into
   a TV to get the difference Zero and the card add.
4. **Loopback (most precise, needs one HDMI cable):** connect the PC's HDMI output to the card instead of the
   Xbox, press Win+P → Extend, quit Zero and run `Zero --loopback` (all modes) or
   `Zero --loopback --mode "1920x1080@60:YUY2,1920x1080@60:NV12"` (interleaved comparison). Add
   `--screenshot out.png` to capture the colour-bar pattern instead.

## Lossless Scaling

Not measured yet. Frame generation has to wait for the next real frame before it can interpolate, so it adds
latency by design (community measurements: +5 to +15 ms at a 60 fps base; adaptive mode about 4 ms more than
fixed). Measure it with method 2 or 3 above, with LS off versus on. Zero's default keeps LS off.
