# ParadoxFist Audio Player

Native Windows audiophile music player written in **Rust + Tauri v2**, featuring a bit-perfect **WASAPI Exclusive / DoP / ASIO Native DSD** engine, 4-mode **Analog Vinyl DSP**, 10-band `f64` parametric equalizer, and a 60 fps multi-material HTML5 Canvas cassette deck.

## Features

- **Bit-Perfect Windows Audio (`paradoxfist-output`)**:
  - **WASAPI Exclusive** (32-bit / 24-bit / 16-bit PCM with TPDF dither & hardware DoP pass-through).
  - **WASAPI Shared** with `rubato` FFT anti-aliased resampling.
  - **Pure-Rust COM ASIO** supporting 32/24/16-bit PCM, DoP, and **ASIO Native DSD** (DSD64 – DSD512).
- **Analog Vinyl DSP (`paradoxfist-dsp`)**:
  - 4-mode floating-point acoustic engine (`Standard`, `Arm Resonance`, `Turntable Resonance`, `Surface Noise`) supporting 44.1 kHz – 384 kHz with `f64` TDF-II filtering.
  - True 10-band graphic EQ (`31 Hz – 16 kHz`, `±10.0 dB` in `0.5 dB` steps) with cascaded peak auto-preamp headroom protection.
  - Clock-family-matched Blackman-Harris windowed-sinc DSD→PCM FIR decimator (DSD64 – DSD512).
- **Full Lossless & DSD Decode (`paradoxfist-decode`)**:
  - FLAC, WAV, ALAC, AIFF, MP3, AAC, OGG, Opus (via `symphonia`), plus pure-Rust `.dsf` / `.dff` readers.
- **SQLite Library (`paradoxfist-library`)**:
  - Incremental transactional scanning, `lofty` tag & cover art extraction, DSF/DFF header + ID3v2 CJK parsing, and portable green-edition `data/library.db` mode (`portable.flag`).
- **Original Multi-Material UI (`paradoxfist-desktop`)**:
  - Cover stage with real-time stereo VU meters, 6 original procedural cassette deck materials with 60 fps spinning hubs and dynamic tape-pack radius, responsive fullscreen proportional scaling (`F11` / `Esc`), and system tray background playback with clean driver teardown on exit.

## Building

```powershell
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release -p paradoxfist-desktop
```

The standalone Windows executable is emitted at `target\release\paradoxfist-desktop.exe`.

## License & Notices

- Source code licensed under the **MIT License**.
- ASIO is a trademark and software of Steinberg Media Technologies GmbH; ParadoxFist interacts with user-installed ASIO drivers purely for hardware interoperability.
