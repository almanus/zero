# TASKS

## Done
- [x] Toolchain (Rust GNU + WinLibs), enumerate card: UGREEN 15389 = USB3, YUY2 1080p60 / NV12 / MJPEG, YUY2 1440p30
- [x] Research verdict (MF async + YUY2 + tearing flip model; LS has no API) and LS research
- [x] Core: mailbox, config, mode policy, stats, signal detector, auto launcher, hotkeys, UI model, controller
- [x] Windows: MF async capture, D3D11 flip/tearing renderer, window, watcher, bench, screenshot (video agent)
- [x] Windows: WASAPI bridge, tray, autostart, Lossless Scaling detection/hotkey/guide (system agent)
- [x] Windows: Direct2D bar, settings sheet, stats overlay, stopwatch, toasts (UI agent)
- [x] macOS: AVFoundation + Metal + CoreAudio + AppKit + menu bar (type-checked both archs; not run)
- [x] CI matrix (Windows x64, macOS universal)
- [x] Live: screenshot of Zero showing the Xbox; auto-open on console signal; 25 min console-off with 0 false opens
- [x] Signal detection redesign (alive picture to open; exact no-signal fingerprint / stall to close)
- [x] Device churn fix (1 device open per session; camera toasts)
- [x] Mode comparison bench; probe moved off the publish path
- [x] Adversarial review + fixes (device fallback, manual close, autostart, release order, resume from sleep, macOS)
- [x] 30 min soak with live Xbox
- [x] HDMI loopback latency (`Zero --loopback`): card 33-50 ms; YUY2 1080p60 verified best
- [x] Colour accuracy via loopback; Auto range now detects full range (verified on Xbox)
- [x] Live unplug/replug: detected, no webcam fallback, automatic recovery (fast retry after re-enumeration added)
- [x] Live auto open/close with console power: closes 3.0 s after off, reopens on power-on, one device open throughout

## Needs the user
- [ ] Optional: whole-chain check with a phone (see LATENCY.md); A/V sync with a microphone
- [ ] Lossless Scaling: create the profile, test Scale now while LS runs elevated, measure added latency

## Next
- [ ] Move audio restart off the UI thread (can block up to 5 s on device changes)
- [ ] Run on a real Mac (start with `Zero --list-modes`)
