# lanview

Single-binary Rust LAN screen streaming server for mobile browsers.

Streams a Windows monitor or window over local Wi-Fi directly to Android Chrome or iOS Safari via low-latency **WebRTC H.264 + stereo Opus audio** (Windows Media Foundation hardware GPU encoder, WASAPI loopback audio, software MFT & JPEG-over-WebSocket fallbacks), with zero mobile app installation, embedded web assets, QR/PIN authentication, remote touch/keyboard control, and automatic idle suspension when no viewers are connected.

## Quick Start

```powershell
cargo run --release
```

Scan the terminal QR code from your phone on the same Wi-Fi network, or open the printed URL and enter the 6-digit PIN. Use the top HUD bar on your phone to toggle **Audio Off/ON** and **Control Off/ON**.

### Common CLI Flags

- `--codec <auto|h264|jpeg>` — Transport/codec mode (default `auto`: WebRTC H.264 with automatic JPEG fallback)
- `--port <PORT>` — HTTP port (default `8787`, auto-increments if busy unless `--strict-port` is set)
- `--ip <ADDR>` — Override advertised LAN IPv4 address
- `--fps <N>` — Target max frames per second (default `60`)
- `--quality <10-95>` — Initial quality level (maps to H.264 bitrate and JPEG quality, default `75`)
- `--max-height <PX>` — Maximum output frame height (default `720`)
- `--max-clients <N>` — Maximum simultaneous viewers (default `1`)
- `--monitor <INDEX>` — Initial monitor index (0-based)
- `--window <TITLE>` — Capture a single window matching title substring
- `--no-cursor` — Hide the mouse cursor in the capture
- `--no-control` — Disable remote mouse and keyboard control completely (otherwise toggleable from the phone HUD; full monitor capture only)
- `--no-audio` — Disable PC-to-phone system audio streaming (WebRTC mode only; stays idle until a viewer turns Audio ON)
- `--audio-bitrate <32-256>` — Opus stereo audio bitrate in kbps (default `96`)
- `--audio-device <SUBSTRING>` — Capture audio from a specific Windows playback device matching the substring (default: system default)
- `--list-audio-devices` — List available Windows audio playback endpoints and exit
- `--bench` — Capture 100 frames locally, save a sample JPEG, and print pipeline timings

### Host Terminal Hotkeys

- `c` — Lock / unlock remote control live (broadcasts mode change and releases held keys)
- `a` — Mute / unmute PC audio streaming live
- `p` — Pause / resume stream
- `k` — Kick all viewers and rotate PIN + QR token
- `q` / `Ctrl+C` — Graceful shutdown

> **Note (Windows WASAPI Audio Loopback):** Shared-mode WASAPI loopback captures post-mix audio, so muting the Windows speaker device silences the loopback stream. To keep PC speakers silent while streaming audio to your phone, route playback to a virtual or secondary output and pass `--audio-device <SUBSTRING>` (discover names via `--list-audio-devices`).

> **Note (Windows UAC / UIPI):** Standard-privilege `SendInput` cannot control elevated (Administrator) windows or UAC prompts. Run `lanview` as Administrator if you need to interact with elevated apps.
