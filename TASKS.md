# TASKS

Owner legend: **W** = Windows video agent, **S** = Windows system agent (audio/tray/autostart/LS),
**U** = Windows UI agent, **M** = macOS agent, **V** = verification agent, **L** = lead.

## Done
- [x] L: toolchain (Rust GNU + WinLibs), enumerate card: UGREEN 15389 = USB3, YUY2 1080p60 / NV12 / MJPEG, YUY2 1440p30
- [x] L: research verdict (MF async + YUY2 + tearing flip model; LS has no API)
- [x] L: core (mailbox, config, modes policy, stats, signal detector, auto launcher, hotkeys, UI model, controller)
- [x] L: platform interface (CaptureBackend, AudioBackend, CaptureSink, Options) + stubs

## In progress
- [ ] W: MF async capture, D3D11 flip/tearing renderer, window, app orchestration, watcher, screenshot, bench
- [ ] S: WASAPI low-latency bridge, tray, autostart, Lossless Scaling detection/hotkey/guide
- [ ] U: Direct2D Apple-style bar, settings sheet, stats overlay, stopwatch, toasts
- [ ] M: AVFoundation + Metal + CoreAudio + AppKit + menu bar (compile-checked)
- [ ] L: CI matrix (windows + macos), README, LATENCY.md

## Next
- [ ] V: live Xbox test, latency numbers, 30 min soak, unplug/replug, card-in-use, auto open/close with console power
- [ ] L: release binary
