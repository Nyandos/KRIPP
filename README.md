# KRIPP / KROPP

Ultra-lightweight Windows 11 replay-buffer game/desktop clipper (`KRIPP`) and its companion settings/clip editor GUI (`KROPP`), written in Rust.

## Motivation

Existing replay clippers (OBS, GPU vendor overlays, and Electron-based recorders) carry significant resident overhead, UI bloat, or background telemetry that degrades frame pacing during competitive games.

`KRIPP` and `KROPP` are built as **two independent binaries sharing a single workspace and Win32 IPC contract** for strict fault and resource isolation:

- **`kripp` (Resident Daemon)**: Captures video via borderless `Windows.Graphics.Capture` (WGC) with automatic session recovery and zero-copy Direct3D 11 -> NVENC encoding, mixes WASAPI loopback + microphone audio into an in-memory ring buffer, and writes MP4 clips on hotkey press — with zero GUI runtime overhead while idle or gaming.
- **`kropp` (Companion GUI)**: Launched only when needed to configure `kripp` (video, replay duration, multi-modifier/dual-key hotkeys, microphone gain, save chime), preview recorded clips at 720p with synced audio via Windows `IMFMediaEngine`, and trim/copy clips cleanly.

## Highlights

- **Low Resident Footprint**: Measured average **~99 MB RAM**, **< 1% CPU**, and **0 KB/s idle disk writes** while buffering 1080p 60fps in memory (vs. ~1.7 GB average RAM for typical Electron-based clippers).
- **Windows 11 Native Zero-Copy Pipeline**: `Windows.Graphics.Capture` (borderless, automatic recovery on sleep/lock/mode-switch) -> D3D11 `ID3D11VideoProcessor` (BGRA -> NV12) -> Media Foundation hardware H.264 (`IMFDXGIDeviceManager`).

## Workspace Structure

```text
KRIPP/
├── src/            # kripp: resident replay buffer daemon
│   ├── video/      # Windows.Graphics.Capture (WGC), D3D11 VideoProcessor, MF H.264 encoder
│   ├── audio/      # WASAPI loopback & microphone capture, AAC encoding
│   ├── buffer.rs   # In-memory ring buffer
│   ├── muxer.rs    # MP4 muxing
│   ├── hotkey.rs   # Global Win32 hotkeys (single-key & dual-key chords)
│   └── tray.rs     # System tray & Win32 IPC loop
├── kropp/          # kropp: companion settings & clip trimmer GUI (eframe/egui, IMFMediaEngine)
├── shared/         # kripp-shared: TOML config, audio device enumeration, chime synth, Win32 IPC
└── assets/         # Application icons (embedded into kripp.exe / kropp.exe at build time)
```

## Build

Requires **Windows 11** and a Rust toolchain (2021 edition).

```powershell
# Build both kripp.exe and kropp.exe
cargo build --release --workspace
```

The release binaries are output to `target\release\kripp.exe` and `target\release\kropp.exe`. Place them in the same folder so `kropp` can start, stop, and hot-reload `kripp`.

## Known Issues

- **Chromium browser rendering freezes with WGC + Windows MPO**: On some Windows 11 systems (especially high-refresh-rate monitors with NVIDIA GPUs), keeping a `Windows.Graphics.Capture` session active while Chromium-based browsers (Chrome, Brave, Edge) play hardware-accelerated video (e.g., YouTube) or during Discord screen sharing may occasionally freeze the browser's rendering due to a known Windows DWM / Multi-Plane Overlay (MPO) conflict. KRIPP itself remains unaffected.
  - **Workarounds (environment-side)**:
    - Disable Windows MPO (`HKLM\SOFTWARE\Microsoft\Windows\Dwm` -> `OverlayTestMode` DWORD = `5`, reboot required), or
    - Change the browser's ANGLE backend (`chrome://flags/#use-angle` -> `D3D11` or `OpenGL`).

## License

[MIT](LICENSE)
