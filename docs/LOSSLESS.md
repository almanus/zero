# Zero + Lossless Scaling (optional)

[Lossless Scaling](https://store.steampowered.com/app/993090/Lossless_Scaling/) (LS) is a separate
paid Steam app that can upscale a window (LS1, FSR, ...) and generate extra frames (LSFG) for it.
Zero works without it. **Zero's default is LS mode "Off"**: the pure capture path, lowest latency.

Zero only treats LS as a normal installed program: it checks whether LS is installed/running,
reads LS's own hotkey from `%LOCALAPPDATA%\Lossless Scaling\Settings.xml` (read-only), and can
press that hotkey for you ("Scale now"). It never changes, patches or ships any LS file, and it
never starts LS for you. There is no public LS API or command line; everything below is set up
once inside LS.

## 1. Profile for Zero (do this once)

1. Start Lossless Scaling.
2. Add a profile (the `+` under the profile list) and name it `Zero`.
3. In the profile, set the application filter to `Zero.exe` (or the window title `Zero`).
4. Turn **Auto Scale** on, so LS scales Zero by itself whenever Zero is the active window.
   Without Auto Scale, press the LS hotkey (default **Ctrl+Alt+S**) with Zero focused, or use
   Zero's **Scale now** button/hotkey.

## 2. Settings for every mode (lowest latency)

| LS setting | Value | Why |
|---|---|---|
| Capture API | **DXGI** (use **WGC** if you get a black screen) | DXGI is the cheaper capture |
| Sync mode | **Off (allow tearing)** | No extra wait for vblank |
| Max frame latency | **3** | Lower values can crash LS |
| Queue target | **1** | 0 is a little lower latency but can stutter |
| Draw FPS | only while testing | Overlay costs a little GPU time |
| Clip cursor | **Off** | You play with a controller; no need to trap the mouse |
| Other overlays (Steam, Discord, NVIDIA, RTSS) | **Off** | They can break LS capture or add latency |

Exclusive fullscreen is not supported by LS. Zero never uses it (windowed or borderless only),
so this never applies.

## 3. Per mode

Pick the same mode in Zero (Settings > Lossless Scaling > Mode) so Zero sizes its window for LS.

### Upscale only
- Zero: LS mode **Upscale**. Zero shows a 1:1 1920x1080 window (no scaling of its own), so LS
  gets the untouched console picture.
- LS: Scaling type **LS1** or **FSR**, Scaling mode **Auto**, Fit **Aspect ratio**,
  Frame generation **Off**.

### Frame generation only
- Zero: LS mode **Frame gen**. Zero stays borderless fullscreen at 2560x1440.
- LS: Scaling type **Off**, Frame generation **LSFG 3**, then either
  - **Adaptive**, target **165** (monitor without VRR), or
  - **Fixed X2** (monitor with VRR / G-Sync; about 4 ms less latency than Adaptive),
  - Flow scale **65-75**.

### Both
- Zero: LS mode **Both** (1:1 1920x1080 window).
- LS: combine the two sections above (LS1 or FSR upscaling + LSFG 3).

## 4. Latency, honestly

Zero's own path is capture -> present with nothing in between. Every LS feature adds to that:

- **Upscaling** costs one extra window capture and one extra present: a few ms plus GPU load.
- **Frame generation** has to wait for the *next real frame* before it can interpolate, so it
  adds delay on top of the capture card: community measurements put it at roughly
  **+5 to +15 ms at a 60 fps base**, with Adaptive about 4 ms more than Fixed, plus GPU load.
  Sources:
  [Steam discussion](https://steamcommunity.com/app/993090/discussions/0/598517164755927068),
  [GameGPU test](https://en.gamegpu.com/news/zhelezo/rtx-3080-i-rtx-2060-protestirovali-v-lossless-scaling-pri-120-fps-na-zaderzhku-vvoda),
  [settings guide](https://sageinfinity.github.io/docs/Guides/bestsettings).
- The Xbox sends 60 fps over the capture card, so frame generation makes motion look smoother
  but never makes the game respond faster. For the lowest input lag keep LS **Off**.

## 5. Good to know

- **Focus:** LS stops scaling when Zero loses focus (for example when you click another
  window), unless **Multi Display Mode** is on in LS.
- **Dual GPU:** LS can run frame generation on a second GPU or an iGPU (Preferred GPU setting).
  This PC currently has only the RTX 3060 Ti active (the i5-11400's iGPU is disabled / not
  present), so everything runs on the RTX.
- **Hotkey:** LS's default scaling hotkey is **Ctrl+Alt+S**. Zero's **Scale now** sends the
  hotkey stored in Zero's config (`[lossless] ls_hotkey`, default `"Ctrl+Alt+S"`). Zero can
  read the hotkey LS actually uses from LS's settings file, so if you change it in LS, update
  Zero to match.
- **Admin rights:** LS is often set to "Start as admin". Windows then blocks keystrokes that a
  normal (non-admin) app sends while an *admin* window has focus. Zero therefore focuses its
  own window first and sends the hotkey to itself; LS still sees it because its hotkey is
  global. If Scale now reports that input was blocked, click Zero once and press the LS hotkey
  yourself, or turn Auto Scale on.
