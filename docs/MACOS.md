# Zero on macOS

Status: **type-checked only.** The macOS layer was written and compiled with
`cargo check` / `cargo clippy` for `aarch64-apple-darwin` and `x86_64-apple-darwin` from a
Windows machine. It has not been run on a Mac yet. The CI macOS job is the first real build.

## Build

Requirements: macOS 12 or newer, Xcode command line tools (`xcode-select --install`), Rust.

```sh
cargo build --release            # target/release/Zero
scripts/bundle-macos.sh          # dist/Zero.app (Info.plist + ad-hoc codesign)
# or in one go, optionally universal (arm64 + x86_64):
scripts/bundle-macos.sh --build
scripts/bundle-macos.sh --universal
```

The bundle script sets `MACOSX_DEPLOYMENT_TARGET=12.0` when it builds. For a manual build
targeting older systems, export it yourself. To sign with a real identity:
`ZERO_SIGN_IDENTITY="Developer ID Application: …" scripts/bundle-macos.sh` (hardened runtime
plus camera/audio-input entitlements).

Run it:

```sh
open dist/Zero.app                       # viewer + menu-bar item
open dist/Zero.app --args --background   # menu-bar agent only, opens the viewer on signal
dist/Zero.app/Contents/MacOS/Zero --list-modes
dist/Zero.app/Contents/MacOS/Zero --bench 10
```

`Zero.app` is an agent app (`LSUIElement`), so it lives in the menu bar (display icon). While the
viewer is open it switches to a regular app (Dock icon, ⌘-Tab, app menu) and back to an agent
when the viewer closes.

## Permissions

The first time it opens the capture card, macOS asks for **Camera** access, and for
**Microphone** access when audio starts (the card's audio is a microphone-class input). The
usage strings live in the bundle's Info.plist. If you denied it once:
System Settings › Privacy & Security › Camera (and › Microphone), enable Zero, then reopen it.

Run from a terminal without the bundle, macOS attributes the request to the terminal app.
That works for `--list-modes` and `--bench`. For daily use, use the bundle.

The ad-hoc signature changes with every build. macOS may then ask for permission again (TCC
keys grants on the code signature).

## Start at login / background agent

Settings › Behavior › *Start at login* uses `SMAppService.mainAppService` on macOS 13+ (shows up
in System Settings › General › Login Items). A login launch carries no arguments, so Zero
detects it from the launch Apple event (`keyAELaunchedAsLogInItem`) and starts as the
background agent. On macOS 12, or when running the bare binary, it writes
`~/Library/LaunchAgents/app.zero.viewer.plist`, which starts Zero with `--background`.

The agent keeps the card open in its cheapest uncompressed mode
(`core::modes::select_watch_mode`), probes ~4 frames per second, opens the viewer when a picture
appears and closes it after the grace period once the signal is gone. Closing the viewer by
hand while the console is on keeps it closed until the signal drops once. Menu: Open, Settings,
Pause auto-launch, Quit. Launching Zero.app again while the agent runs hands "open" over to the
running copy, so you never get two instances fighting over the card.

## Controls

| Action | Keys / mouse |
|---|---|
| Fullscreen (borderless, menu bar + Dock auto-hide) | F11, ⌃⌘F, double click, bar button |
| Settings | ⌘, (or the hotkey from config), bar button, menu bar |
| Mute / stats / stopwatch / screenshot | hotkeys from `config.toml` (defaults Ctrl+M, F3, F9, F12) |
| Quit | ⌘Q, Ctrl+Q |

Hotkeys come from `[hotkeys]` in `~/Library/Application Support/Zero/config.toml`. On the Mac,
⌘ also matches a `Ctrl+…` binding, so the shared defaults feel native. F-keys may need **fn**
depending on the keyboard setting. Moving the mouse shows the bottom bar. It and the cursor hide
again after `ui.autohide_ms`.

Screenshots go to `~/Pictures/Zero/` (PNG, converted from the captured frame, not the screen).

The *Lossless Scaling* section is hidden on macOS (`LsStatus::Unsupported`). The built-in
alternative is the shader's **Integer** / **Sharp** scaling plus the optional **Sharpen**
(off by default).

The windowed frame in `config.toml` (`[window] x, y, width, height`) is stored in points on macOS
(Cocoa screen coordinates, origin bottom-left), not physical pixels.

## Latency design

* **Capture:** `AVCaptureSession` with `AVCaptureSessionPresetInputPriority`. `activeFormat` and
  `activeVideoMin/MaxFrameDuration` are set explicitly from `device.formats` (no preset
  guessing). `AVCaptureVideoDataOutput` gets the *native* pixel format (no conversion) and
  `alwaysDiscardsLateVideoFrames = YES`. The delegate runs on a serial user-interactive queue.
  MJPEG modes are decoded by AVFoundation to `2vuy`, which adds latency, so they are only picked
  when nothing uncompressed reaches the frame rate. Lower-level UVC access is not possible on
  macOS 12.3+ (UVCAssistant owns the device) and is not attempted.
* **Hand-off:** the delegate retains the `CVPixelBuffer` (no copy), swaps it into the
  single-slot mailbox (a newer frame replaces an unconsumed one) and signals a dispatch
  semaphore. Per frame it does no logging, takes no locks (the signal probe uses `try_lock`
  ~4×/s, after publishing) and allocates only the mailbox box.
* **Render:** a dedicated thread at user-interactive QoS wakes on the semaphore, wraps the
  buffer as Metal textures with `CVMetalTextureCache` (zero copy over the IOSurface). Packed
  4:2:2 uses the hardware formats `GBGR422` (`yuvs`) / `BGRG422` (`2vuy`), NV12 uses an R8 + RG8
  plane pair. It draws one triangle: BT.709 YCbCr→RGB (limited or full), aspect-correct
  Linear / Integer / Sharp / Nearest, optional 4-tap sharpen, letterbox by clear. Then it
  presents immediately.
* **Present:** `CAMetalLayer` with `maximumDrawableCount = 2`, `framebufferOnly`,
  `displaySyncEnabled = false` in the default *Instant* mode (present on arrival, may tear) and
  `true` in *VSync* mode. Fullscreen is a borderless window covering the screen. With the bar
  and stats hidden, the window is one opaque layer, which allows direct-to-display scan-out (no
  WindowServer composition). The native fullscreen Space is avoided on purpose.
* **Audio:** two AUHAL units (card input → output) with 128-frame IO buffers where the device
  allows. A lock-free SPSC ring sits between them, with the A/V delay as its target fill and
  inaudible ±1-frame drift correction. The callbacks do no locks and no allocation.
* **Stopwatch** (bar button / F9): a 7-segment millisecond counter with two 10-cell bars (10 ms
  and 100 ms steps) and a per-frame blip, drawn in the same render pass. For glass-to-glass
  numbers, loop the Mac's display back into the card (mirror to the card's HDMI input). Film
  the screen in slow motion: live counter minus the counter inside the captured picture equals
  the latency.

Stats overlay (F3): input/output fps, drops, late frames, arrival→present (avg/p99/max),
arrival→texture, **OS capture age** (sample timestamp vs. the session's synchronization clock),
jitter and the audio latency breakdown.

## Untested / known risks

Everything below needs a real Mac and the UGREEN 15389:

* Which pixel formats AVFoundation reports for the card (`--list-modes`), and whether
  `yuvs`/`2vuy` 1080p60 is offered natively.
* `CVMetalTextureCache` accepting `GBGR422` / `BGRG422` for the capture buffers. If it refuses,
  the renderer switches once to an RG8 fallback with manual chroma reconstruction (logged). If
  both fail, the picture stays black.
* Shader compilation (`shaders.metal` is compiled at runtime; a syntax error would show up as
  "Metal init failed" in `~/Library/Application Support/Zero/zero.log`).
* Real glass-to-glass latency vs. Windows, and whether macOS really goes direct-to-display in
  borderless fullscreen (check with Quartz Debug / "Flash screen updates").
* `AVCaptureSession.startRunning` is called on the main thread (blocks the UI for a moment on
  open/reconnect).
* Audio: picking the card's audio input automatically (name match with the video device,
  then capture-card name hints). It never falls back to a microphone. Pick the input in
  Settings if needed. Drift correction and the 128-frame buffers are unmeasured.
* Login-item detection for `SMAppService` launches. If it misdetects, the viewer opens at login
  instead of the silent agent. Unplug/replug and "device in use by another app" handling.
* Minimum macOS version: symbols newer than macOS 12 (`AVCaptureDeviceTypeExternal`,
  `AVCaptureSessionPresetInputPriority`, `SMAppService`) are resolved at runtime, but this
  has only been reasoned about, not run on macOS 12.
