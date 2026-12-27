# lanview

Single-binary Rust LAN screen streaming server for mobile browsers.

Streams a Windows monitor or window over local Wi-Fi directly to Android Chrome or iOS Safari via low-latency **WebRTC H.264** (Windows Media Foundation hardware GPU encoder with software MFT & JPEG-over-WebSocket fallbacks), with zero mobile app installation, embedded web assets, QR/PIN authentication, and automatic idle suspension when no viewers are connected.

## Quick Start

```powershell
cargo run --release
```

Scan the terminal QR code from your phone on the same Wi-Fi network, or open the printed URL and enter the 6-digit PIN.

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
- `--control` — Enable remote mouse and keyboard control from mobile browsers (disabled by default; full monitor capture only)
- `--bench` — Capture 100 frames locally, save a sample JPEG, and print pipeline timings

### Host Terminal Hotkeys

- `c` — Toggle remote control ON / OFF live (broadcasts mode change and releases held keys)
- `p` — Pause / resume stream
- `k` — Kick all viewers and rotate PIN + QR token
- `q` / `Ctrl+C` — Graceful shutdown

> **Note (Windows UAC / UIPI):** Standard-privilege `SendInput` cannot control elevated (Administrator) windows or UAC prompts. Run `lanview` as Administrator if you need to interact with elevated apps.
