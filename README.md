# Walkman RS — NW-WM1 Edition for Windows

Native Windows Hi-Res audio player rewritten in **Rust + Tauri v2**, bringing the reverse-engineered **Sony NW-WM1A/WM1Z Vinyl Processor (REALVINYL)** DSP, true 10-band graphic EQ, bit-perfect **WASAPI Exclusive / DoP**, and **ASIO Native DSD** to desktop USB DACs (tested with Topping DX3 Pro+).

## Features
- **NW-WM1A RealVinyl DSP (`walkman-dsp`)**: 1:1 pure-Rust stereo `f32` implementation of all 4 reverse-engineered modules (`Standard`, `Arm Resonance`, `Turntable Resonance`, `Surface Noise`) with original ROM impulse tables, supporting 44.1 kHz – 384 kHz.
- **True 10-Band Walkman EQ**: 31 Hz – 16 kHz (`±10 dB`, `0.5 dB` step) using `f64` RBJ peaking biquads with automatic headroom preamp.
- **Bit-Perfect Windows Audio (`walkman-output`)**:
  - **WASAPI Shared** (automatic rate matching)
  - **WASAPI Exclusive** (event-driven 32/24/16-bit PCM up to 384 kHz + 24/32-bit **DoP**)
  - **Pure-Rust COM ASIO** (64-bit `HKLM\SOFTWARE\ASIO` loader supporting ASIO PCM, DoP, and **ASIO Native DSD `kASIODSDFormat`**)
- **Full Format & DSD Support (`walkman-decode`)**:
  - FLAC, WAV, ALAC, MP3, AAC, Ogg, AIFF via Symphonia
  - `.dsf` (LSB-first bit-reversed) & `.dff` (DSD64 / DSD128 / DSD256 / DSD512)
  - High-speed 64-tap LUT FIR **DSD→PCM** decimator (lets DSD play on any sound card or pass through Vinyl DSP & EQ)
- **SQLite Library (`walkman-library`)**: Incremental folder scanning, `lofty` metadata & cover art, `.dsf`/`.dff` header + ID3v2 CJK tag parsing, `All / Hi-Res / DSD` filtering.
- **NW-WM1 Obsidian-Gold UI (`apps/walkman-desktop`)**: Cover view with real-time L/R VU meters, 60fps HTML5 Canvas **Cassette Tape** view (dynamic shell by DSD / Hi-Res / PCM), live signal-path telemetry bar.

## Build & Test
```powershell
cargo test --workspace
cargo build --release -p walkman-desktop
```
The standalone executable is emitted at `target\release\walkman-desktop.exe`.
