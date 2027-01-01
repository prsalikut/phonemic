# phonemic

A Windows desktop app that lets you use your phone's microphone as a PC microphone, over the internet or your local network.
Nothing to install on the phone: it just opens a web page served by the PC.

```
phone browser --(Cloudflare tunnel or LAN, WebSocket)--> Phone Mic app --> "CABLE Input" --> "CABLE Output" = mic in any app
                                                                 \--> your headphones (optional "Listen")
```

## Requirements

- Windows 10/11
- [VB-Audio Virtual Cable](https://vb-audio.com/Cable/) (free): turns the app's audio into a microphone other apps can select
- Internet on the PC (for the Cloudflare link), or phone and PC on the same Wi-Fi
- [Rust](https://rustup.rs) only if you build from source

## Install & run

**Easiest:** download `phonemic.exe` from the [latest release](../../releases/latest) and double-click it.

**From source:**

```powershell
cargo build --release
.\target\release\phonemic.exe
```

The **Phone Mic** window opens. After a few seconds it shows a QR code with a link like
`https://some-random-words.trycloudflare.com/<secret>/`.

1. Scan the QR code with your phone. It works over mobile data or any Wi-Fi: the PC connects *out* to
   Cloudflare (a free quick tunnel), so routers that block devices from reaching each other don't matter,
   and there's no certificate warning. The first time, the app downloads Cloudflare's `cloudflared`
   (~65 MB, official build) into `%LOCALAPPDATA%\phonemic`.
2. Tap **Start mic** and allow microphone access.
3. The window turns green ("Receiving audio from phone") and the level bar moves when you talk.
4. The link changes each time the app starts; the secret part means only someone with the QR code can use it.
   Audio passes through Cloudflare. Prefer a direct connection? Click **Advanced: connect over local Wi-Fi instead** (needs a router that lets
   devices reach each other; accept the self-signed certificate warning once).
5. In Discord / OBS / Zoom / Windows Sound settings, pick **CABLE Output (VB-Audio Virtual Cable)** as the microphone.

**Want to hear it yourself?** Tick **Listen** and pick your headphones. The virtual cable is silent on its
own: you only hear it in apps that record from it, or with Listen on. Use headphones to avoid feedback.

The phone reconnects automatically if the PC app restarts. Keep the phone page open with the screen on.
The first time, allow the app through Windows Firewall when asked.

## Troubleshooting

- **I can't hear anything.** That's expected: the audio goes into the virtual cable. Tick **Listen**.
  If Listen shows `(none)`, Windows has no speakers or headphones active: connect headphones or enable your
  speakers in Sound settings, then click **Refresh devices**. Also make sure your Windows default *playback*
  device isn't "CABLE Input", or you won't hear any PC sound at all.
- **Choppy audio**: the app adapts its smoothing buffer (shown under the status) to the connection; it
  settles within a few seconds. Mobile data with weak signal will still drop out.
- **Status stays "Waiting for phone".** Allow `phonemic.exe` through Windows Firewall (Private networks), check
  both devices are on the same network, and if the PC has several networks pick the right one in the
  **Network** dropdown.
- **"Mic access failed ... must be HTTPS"** on the phone: use `https://`, not `http://`.
- **"VB-Audio Virtual Cable not found"**: install it, or re-enable it if it was disabled. Run
  `scripts/enable-vbcable.ps1`, or in Sound settings > More sound settings > right-click > Show Disabled
  Devices, enable **CABLE Input** (Playback) and **CABLE Output** (Recording). Then click **Refresh devices**.
- **Echo / too quiet**: the page enables the phone's echo cancellation, noise suppression and auto gain;
  use the gain slider on the phone for more volume.

## How it works

- `src/main.rs`: the desktop window (egui): QR code, status, level meter, device pickers.
- `src/server.rs`: serves the phone page on the LAN (HTTPS, self-signed cert) and on a private loopback port for the tunnel (behind a secret token). Audio arrives over a WebSocket, with HTTPS POSTs as a fallback.
- `src/tunnel.rs`: runs `cloudflared` for the public link and waits until its DNS name is live.
- `src/audio.rs`: per-device queues with a linear resampler, and cpal output streams. Latency is capped at
  about 0.5 s, with an adaptive jitter buffer (80-500 ms) for smooth playback over the internet.
- `static/index.html`: phone page; captures the mic with `getUserMedia` and reports errors back to the app.
- `static/worklet.js`: AudioWorklet that converts samples to 16-bit PCM in 20 ms chunks.
