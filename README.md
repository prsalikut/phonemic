# phonemic

Use your phone's microphone as a microphone on your Windows PC, over your local network.
Nothing to install on the phone: it just opens a web page served by the PC.

```
phone browser ──(HTTPS + WebSocket, 16-bit PCM)──▶ phonemic.exe ──▶ "CABLE Input" ──▶ "CABLE Output" = mic in any app
```

## Requirements

- Windows PC with [Rust](https://rustup.rs) (MSVC toolchain)
- [VB-Audio Virtual Cable](https://vb-audio.com/Cable/) (free) — turns the app's audio output into a microphone other apps can select
- Phone and PC on the same Wi-Fi / LAN

## Build & run

```powershell
cargo run --release
```

It prints something like:

```
phonemic running
  output device : CABLE Input (VB-Audio Virtual Cable) (48000 Hz, 2 ch)
  on your phone : https://192.168.1.36:8443
  in apps, choose "CABLE Output" as the microphone
```

1. On your phone, open the `https://…:8443` address it printed.
2. The browser warns about the certificate (it's self-signed, generated at startup). Tap **Advanced → Proceed**.
3. Tap **Start mic** and allow microphone access. The level bar should move when you talk.
4. In Discord / OBS / Zoom / Windows Sound settings, pick **CABLE Output (VB-Audio Virtual Cable)** as the microphone.

Keep the phone page open and the screen on while using it (the page requests a wake lock).

### Options

| Flag | Meaning |
|---|---|
| `--port 9000` | Listen on another port (default 8443) |
| `--device "name"` | Play into a different output device (substring match, default `CABLE Input`) |
| `--list` | List output devices and exit |

## Troubleshooting

- **Phone can't load the page** — allow `phonemic.exe` through Windows Firewall (Private networks) when prompted, and check both devices are on the same network.
- **"Mic access failed … must be HTTPS"** — use `https://`, not `http://`.
- **"no output device matching CABLE Input"** — VB-Cable is missing or disabled. Install it, or re-enable it: Sound settings → *More sound settings* → right-click → *Show Disabled Devices* → enable **CABLE Input** (Playback) and **CABLE Output** (Recording). `scripts/enable-vbcable.ps1` does this for you.
- **Echo / too quiet** — the page enables the phone's echo cancellation, noise suppression and auto gain; use the gain slider for more volume.

## How it works

- `src/main.rs` — axum HTTPS server (self-signed cert via rcgen), WebSocket endpoint, linear resampler from the phone's rate to the device rate, cpal output stream. Latency is capped at ~200 ms by dropping stale audio.
- `static/index.html` — phone UI; captures the mic with `getUserMedia`.
- `static/worklet.js` — AudioWorklet that converts samples to 16-bit PCM in 20 ms chunks.
