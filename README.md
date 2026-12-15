# KRIPP / KROPP

Ultra-lightweight Windows replay-buffer game/desktop clipper (`KRIPP`) and its companion settings/clip viewer GUI (`KROPP`), written in Rust.

## Motivation

Existing replay clippers (OBS, GPU vendor overlays, and Electron-based recorders) carry significant resident overhead, UI bloat, or background telemetry that degrades frame pacing during competitive games.

`KRIPP` and `KROPP` are designed as **two independent binaries sharing a single workspace and IPC contract**:

- **`kripp` (Resident Daemon)**: Captures video and audio directly via native Windows APIs into an in-memory ring buffer and writes MP4 clips on hotkey press — with zero GUI runtime overhead while idle or gaming.
- **`kropp` (Companion GUI — WIP)**: Launched only when needed to adjust configuration, preview/trim clips, or manage recordings, communicating with `kripp` over lightweight Win32 IPC (`kripp-shared`).

## Workspace Structure

```text
KRIPP/
├── src/            # kripp: resident replay buffer daemon
│   ├── video/      # Windows.Graphics.Capture (WinRT), Direct3D 11 / DXGI, Media Foundation encoder
│   ├── audio/      # WASAPI loopback & microphone capture, audio encoding
│   ├── buffer.rs   # In-memory ring buffer
│   ├── muxer.rs    # MP4 muxing
│   ├── hotkey.rs   # Global Win32 hotkeys
│   └── tray.rs     # System tray integration
├── kropp/          # kropp (WIP): companion GUI (eframe / egui, Media Foundation playback)
├── shared/         # kripp-shared: shared TOML config, audio device enumeration, Win32 IPC
└── tools/          # PowerShell telemetry scripts for CPU/memory overhead measurement
```

## Status

- **`kripp`** (Core replay recorder): Functional / actively used
- **`kropp`** (Companion GUI): **WIP** (under active development; packaged together in the same workspace as `kripp`)

## Build

Requires Windows 10/11 and a Rust toolchain (2021 edition).

```powershell
# Build the resident recorder
cargo build --release --bin kripp

# Build the companion GUI (WIP)
cargo build --release --bin kropp
```

## Telemetry

To measure resident CPU/memory footprint while recording:

```powershell
.\tools\telemetry.ps1
.\tools\telemetry_summary.ps1
```

## License

[MIT](LICENSE)
