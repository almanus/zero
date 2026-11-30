# Xbox settings for capture

Set these on the Xbox (Settings → General → TV & display options). They come from the research pass in
LATENCY.md; each one fixes a known capture problem.

| Setting | Value | Why |
|---|---|---|
| Resolution | **1080p** | The card captures 1920×1080 @ 60 uncompressed (YUY2). The console sends exactly that, so nothing is scaled twice. |
| Refresh rate | **60 Hz** | 120 Hz is not supported by this card's capture path and can cause "no signal". |
| Allow variable refresh rate (VRR) | **Off** | VRR is a common cause of "no signal" on UVC cards. |
| Allow auto low-latency mode (ALLM) | Off | The card ignores it, and switching it can renegotiate the link. |
| Video modes → Allow 4K / HDR10 / Auto HDR / Dolby Vision | **Off** | The card has no HDR. With HDR on, the picture comes through washed out or not at all. |
| Video fidelity → Color depth | 8 bits per pixel (24-bit) | Matches the card's YUY2 output. Higher depths are dithered away anyway. |
| Video fidelity → Color space | Standard (recommended) | Zero's color range set to **Auto/Limited** matches this. If you pick "PC RGB" on the Xbox, set Zero's color range to **Full**. |

**HDCP:** games are never HDCP-protected on Xbox. Media apps (Netflix, Disney+, Blu-ray) switch HDCP on and the card then
shows a blank picture. Close those apps or restart the console to get the game picture back.

**Turning the console off:** when the Xbox powers down, the HDMI signal stops and the card keeps streaming its own
"no signal" picture, or stops streaming. Zero handles both: it closes the viewer after the grace period (default 3 s).
If your card shows a static logo instead of a flat screen, open **Settings → Learn "no signal" screen** once while the
console is off, so Zero recognizes it.
