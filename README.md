# ParadoxFist Audio Player

轻量级原生 Windows 无损 / DSD 发烧音乐播放器，基于 **Rust + Tauri v2** 构建。支持位精确 **WASAPI 独占 / DoP / ASIO Native DSD**、4 模式模拟黑胶 DSP、10 段 `f64` 参量均衡器与 6 款原创多材质 60fps 拟物磁带机。

## 磁带机界面预览

| Ceramic IV · DSD128 Native | Obsidian Metal · 192kHz / 24-bit | Amber Master · Lossless Archive |
| :---: | :---: | :---: |
| ![Ceramic IV Cassette Deck](docs/screenshots/cassette-ceramic.png) | ![Obsidian Metal Cassette Deck](docs/screenshots/cassette-obsidian.png) | ![Amber Master Cassette Deck](docs/screenshots/cassette-amber.png) |

## 核心特性

- **位精确输出**：WASAPI Exclusive（32/24/16-bit PCM + TPDF 抖动 + DoP 硬解）、WASAPI Shared（`rubato` FFT 抗混叠重采样）、纯 Rust COM **ASIO**（PCM / DoP / Native DSD64–DSD512）。
- **全格式解码**：FLAC / WAV / ALAC / AIFF / MP3 / AAC / OGG / Opus，以及原生 `.dsf` / `.dff` 与 ID3v2 中文标签解析。
- **高频修复（HF Restore）**：纯 Rust `f64` 自适应截止检测 + 偶/奇次谐波重建与瞬态空气感补偿（3 档强度，默认仅对有损音源生效、无损/DSD 自动旁路）；支持可选 **`rubato` 2× FFT 升频**（≤96 kHz PCM 先升频至 88.2–192 kHz 再重建超高频）。
- **模拟黑胶 & 10 段 EQ**：4 模式 × 3 档浓度（原厂参考 / 温润增强 / 浓郁黑胶）浮点模拟黑胶引擎（44.1–384 kHz，`f64` TDF-II）、10 段参量均衡器（31 Hz–16 kHz，±10 dB + 级联自动防削波）；播放 DSD 开启需 PCM 的音效时自动无缝切换 DSD→PCM 软解。
- **胆机模拟（NAM 电子管引擎）**：内嵌纯 Rust MIT `nam-rs` 推理内核，支持自动扫描 `nam/` 目录或界面手动导入外部 `.nam` 电子管模型（源码仓库不含任何权重文件；Release 发行版附带编号模型包 `01.nam`–`08.nam`），具备双单声道立体声、`-18 dBFS` 自动响度归一、5 Hz DC 直流阻断、A2 Slim 轻量档与自动 48 kHz 抗混叠重采样桥接（相位对齐干湿混合）。
- **桌面体验**：6 款原创多材质高精度 Canvas 磁带（按音质自动匹配 / 手动切换，60fps 旋转齿盘与动态余量卷径）、`F11` 全屏等比缩放、系统托盘后台播放（安全释放 DAC 驱动）与免安装绿色便携模式（`portable.flag` + `data/library.db`）。

## 快速使用

- **直接下载绿色版**：前往 [Releases](https://github.com/paradoxkagami/paradoxfist-audio-player/releases) 下载 `ParadoxFist-Audio-Player-Windows-x64-portable.zip`，解压后双击 `ParadoxFist.exe` 即用（Windows 10/11 64-bit，免安装）。
- **从源码构建**：
  ```powershell
  cargo clippy --workspace --all-targets -- -D warnings
  cargo test --workspace
  cargo build --release -p paradoxfist-desktop
  ```

## License

MIT License. See [LICENSE](LICENSE).  
*ASIO is a trademark of Steinberg Media Technologies GmbH; supported purely for hardware driver interoperability.*
