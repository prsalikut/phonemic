# phonemic

A Windows desktop app that lets you use your phone's microphone as a PC microphone over your local network.
Nothing to install on the phone: it just opens a web page served by the PC.

```
phone browser --(HTTPS, 16-bit PCM)--> Phone Mic app --> "CABLE Input" --> "CABLE Output" = mic in any app
                                                                 \--> your headphones (optional "Listen")
```

## Requirements

- Windows 10/11
- [VB-Audio Virtual Cable](https://vb-audio.com/Cable/) (free): turns the app's audio into a microphone other apps can select
- Phone and PC on the same Wi-Fi / LAN
- [Rust](https://rustup.rs) only if you build from source

## Install & run

**Easiest:** download `phonemic.exe` from the [latest release](../../releases/latest) and double-click it.

**From source:**

```powershell
cargo build --release
.\target\release\phonemic.exe
```

The **Phone Mic** window opens with a QR code and an address like `https://192.168.1.36:8443`.

1. On your phone (same Wi-Fi), scan the QR code or type the address.
2. The browser warns about the certificate (self-signed, made by the app). Tap **Advanced > Proceed**.
   You only need to do this once; the certificate is saved in `%APPDATA%\phonemic`.
3. Tap **Start mic** and allow microphone access.
4. The window turns green ("Receiving audio from phone") and the level bar moves when you talk.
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
- `src/server.rs`: HTTPS server (self-signed cert via rcgen, kept between runs). Audio arrives as small HTTPS POSTs, because iPhone Safari blocks WebSockets to self-signed certificates.
- `src/audio.rs`: per-device queues with a linear resampler, and cpal output streams. Latency is capped at
  about 200 ms by dropping stale audio.
- `static/index.html`: phone page; captures the mic with `getUserMedia` and reports errors back to the app.
- `static/worklet.js`: AudioWorklet that converts samples to 16-bit PCM in 20 ms chunks.
