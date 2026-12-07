# Zero

Ultra-low-latency viewer for USB (UVC) HDMI capture cards, built for playing a console through the card.
Zero puts each captured frame on screen as fast as the hardware allows. Everything else is secondary.

* **Windows:** Media Foundation (async source reader, raw YUY2/NV12) → D3D11 flip model with tearing, presenting the
  instant a frame arrives. WASAPI low-latency audio bridge. Direct2D UI drawn in the same swap chain.
* **macOS:** AVFoundation (native format, late frames discarded) → CVMetalTextureCache zero-copy → CAMetalLayer
  (2 drawables, display sync off). CoreAudio bridge. AppKit UI.
* **Core:** Rust. No frame queues: the capture callback writes into a single lock-free "latest frame" slot and the
  renderer always shows the newest frame. Color conversion (BT.709, limited/full) and scaling happen in one GPU pass.

## Download (Windows)

1. Go to the [**Releases**](../../releases/latest) page and download `Zero-windows-x64.zip`.
2. Unzip it anywhere and run `Zero.exe`. There is no installer and nothing else to install.
3. Plug in your USB capture card and the console picture appears. Set the console to 1080p60, SDR, VRR off.

Windows SmartScreen may say "unknown publisher" because the exe is not code-signed: click **More info → Run anyway**.
It was tested with a UGREEN 15389 USB3 card (YUY2 1080p60) on Windows 11; other UVC cards should work but are untested.
Windows will show its normal "camera in use" notification each time the card is opened. Zero needs no network access.

On macOS, build it yourself (see below).

## Using it

| | |
|---|---|
| Open the viewer | run `Zero.exe` (also starts the tray icon) |
| Background agent | `Zero.exe --background` (what "start at login" uses): opens the viewer when the console turns on, closes it ~3 s after it turns off |
| Fullscreen | **F11** or double-click |
| Bar / settings | move the mouse, a bar fades in at the bottom; gear = settings |
| Hotkeys | F11 fullscreen · Ctrl+M mute · F3 stats · F12 screenshot · F9 latency stopwatch · Ctrl+, settings · Ctrl+Q quit |
| Config file | `%APPDATA%\Zero\config.toml` (macOS: `~/Library/Application Support/Zero/config.toml`). All hotkeys are rebindable there |
| List card modes | `Zero.exe --list-modes` |

Set the console to 1080p60, SDR, VRR off. See [docs/XBOX.md](docs/XBOX.md).

### Mode selection

Zero lists every mode the card offers (`--list-modes`) and by default picks the **highest frame rate at 1080p**,
preferring uncompressed YUY2/NV12 over MJPEG (MJPEG has to be decoded, which adds latency and CPU load). The mode picker in
settings remembers your choice. Which mode is actually fastest on this card was measured, not assumed: see
[LATENCY.md](LATENCY.md).

### Lossless Scaling (Windows, optional, off by default)

Zero can act as a clean source window for Lossless Scaling (upscaling and/or frame generation). Zero never edits LS
files. It detects whether LS is installed/running, can send LS's hotkey ("Scale now"), and ships a setup guide with the
exact settings: [docs/LOSSLESS.md](docs/LOSSLESS.md). Frame generation always adds latency, because it has to wait for the next
real frame. The default path keeps LS off.

## Building

Requirements: Rust stable (1.85+).

**Windows (MSVC toolchain, recommended):**
```powershell
cargo build --release
.\target\release\Zero.exe --list-modes
```

**Windows (GNU toolchain):** this repo was developed with `stable-x86_64-pc-windows-gnu` plus the WinLibs MinGW
package, which provides `dlltool`/`as` for the `windows` crate's raw-dylib imports:
```powershell
winget install BrechtSanders.WinLibs.POSIX.UCRT
cargo build --release
```

**macOS:**
```bash
cargo build --release
scripts/bundle-macos.sh        # builds dist/Zero.app with the camera/microphone usage strings, ad-hoc signed
open dist/Zero.app
```
See [docs/MACOS.md](docs/MACOS.md).

CI (`.github/workflows/ci.yml`) builds Windows x64, macOS arm64 and macOS x64 and runs the core unit tests.

## Layout

```
src/core/          platform-independent: mailbox, config, mode policy, stats, signal detection, UI model, controller
src/platform/      shared traits (CaptureBackend, AudioBackend, CaptureSink, Options)
  windows/         Media Foundation, D3D11, WASAPI, Direct2D UI, tray, autostart, Lossless Scaling
  macos/           AVFoundation, Metal, CoreAudio, AppKit UI, menu bar, login item
examples/          ui_demo, audio_bridge, loopback latency tester
```
