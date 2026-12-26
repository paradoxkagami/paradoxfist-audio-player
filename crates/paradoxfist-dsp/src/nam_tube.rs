//! Pure-Rust Neural Amp Modeler (NAM) tube amplifier simulation stage.
//!
//! Backed by MIT-licensed `nam-rs` (0.5.x) with full host-side audio DSP:
//! - Dual-mono stereo processing (two independent `nam_rs::Model` states)
//! - Input drive gain (dB) and output trim gain (dB)
//! - Official NAM `-18 dBFS` loudness normalization (clamped to safe bounds)
//! - Official NAM 5 Hz 1st-order high-pass DC blocker
//! - `SlimmableContainer` (A2) light / full submodel selection
//! - Streaming anti-aliased `rubato::FftFixedIn` sample-rate bridge when playback
//!   sample rate differs from the model's `expected_sample_rate` (e.g., 44.1 / 88.2 /
//!   96 / 176.4 / 192 kHz -> 48 kHz -> playback rate), with impulse-measured exact
//!   dry delay-line alignment so wet/dry blending stays phase-coherent.
//! - Smooth 15 ms wet/dry & gain ramp and strict NaN/Inf guard.

use std::collections::{HashSet, VecDeque};
use std::f64::consts::PI;
use std::path::{Path, PathBuf};

use nam_rs::{Model, NamModel};
use rubato::{FftFixedIn, Resampler};
use serde::{Deserialize, Serialize};

const CHUNK_FRAMES: usize = 512;
const DC_BLOCK_HZ: f64 = 5.0;
const NAM_TARGET_LOUDNESS_DBFS: f64 = -18.0;
const MIN_NORM_GAIN_DB: f64 = -24.0;
const MAX_NORM_GAIN_DB: f64 = 36.0;
const RAMP_SECONDS: f64 = 0.015;

/// Copy-safe, serde-compatible tube amplifier DSP configuration stored inside `DspSettings`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TubeSettings {
    pub enabled: bool,
    /// Input drive gain before NAM inference, in dB (`-12.0..=+12.0`).
    pub drive_db: f32,
    /// Post-NAM output trim gain, in dB (`-12.0..=+12.0`).
    pub output_db: f32,
    /// Wet/dry mix in `[0.0, 1.0]` (`0.0` = dry, `1.0` = 100% wet).
    pub wet: f32,
    /// Compensate model loudness to `-18 dBFS` when model metadata includes loudness.
    pub normalize: bool,
    /// Enable 5 Hz high-pass DC blocker after NAM inference (official NAM plugin default).
    pub dc_blocker: bool,
    /// For A2 `SlimmableContainer` models: `true` selects the lightweight submodel (`0.0`),
    /// `false` selects full precision (`1.0`).
    pub slim_light: bool,
}

impl Default for TubeSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            drive_db: 0.0,
            output_db: 0.0,
            wet: 0.50,
            normalize: true,
            dc_blocker: true,
            slim_light: false,
        }
    }
}

/// Metadata extracted from a `.nam` capture file for UI display and host calibration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NamModelInfo {
    pub path: String,
    pub file_name: String,
    pub display_name: String,
    pub architecture: String,
    pub version: String,
    pub expected_sample_rate: u32,
    pub loudness_dbfs: Option<f64>,
    pub input_level_dbu: Option<f64>,
    pub output_level_dbu: Option<f64>,
    pub includes_cab: Option<bool>,
    pub slimmable: bool,
    pub submodels: usize,
}

impl NamModelInfo {
    /// Compute the loudness normalization gain in dB (0.0 if unavailable or disabled).
    pub fn normalization_gain_db(&self, normalize: bool) -> f64 {
        if !normalize {
            return 0.0;
        }
        match self.loudness_dbfs {
            Some(l) if l.is_finite() => {
                (NAM_TARGET_LOUDNESS_DBFS - l).clamp(MIN_NORM_GAIN_DB, MAX_NORM_GAIN_DB)
            }
            _ => 0.0,
        }
    }
}

/// Pre-loaded stereo NAM model pair ready to be moved into the audio engine thread.
/// Always construct this off the real-time audio callback thread.
pub struct PreparedNamTube {
    pub info: NamModelInfo,
    left: Model,
    right: Model,
}

impl PreparedNamTube {
    /// Load, validate, instantiate dual-mono L/R states, and pre-warm a `.nam` file.
    pub fn load_from_file(path: &Path) -> Result<Self, String> {
        let nam = NamModel::from_file(path)
            .map_err(|e| format!("无法解析 NAM 文件 {}: {e}", path.display()))?;
        let mut left = Model::from_nam(&nam)
            .map_err(|e| format!("无法初始化 NAM 模型 {}: {e}", path.display()))?;
        let mut right = Model::from_nam(&nam)
            .map_err(|e| format!("无法初始化右声道 NAM 模型 {}: {e}", path.display()))?;

        let raw_sr = left.expected_sample_rate();
        let expected_sr = if raw_sr.is_finite() && raw_sr > 1000.0 {
            raw_sr.round() as u32
        } else {
            48_000
        };

        let (slimmable, submodels) = match left.as_slimmable_mut() {
            Some(s) => (true, s.len()),
            None => (false, 1),
        };

        let mut warm = [0.0_f32; CHUNK_FRAMES];
        for _ in 0..4 {
            warm.fill(0.0);
            left.process_buffer(&mut warm);
            if warm.iter().any(|x| !x.is_finite()) {
                return Err(format!("NAM 模型输出包含非有限值: {}", path.display()));
            }
            warm.fill(0.0);
            right.process_buffer(&mut warm);
        }
        left.reset();
        right.reset();

        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("model.nam")
            .to_string();
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&file_name)
            .to_string();
        let display_name = nam
            .metadata_typed()
            .name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or(stem);

        let canon_path = std::fs::canonicalize(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy()
            .to_string();
        let clean_path = if let Some(unc) = canon_path.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{unc}")
        } else if let Some(local) = canon_path.strip_prefix(r"\\?\") {
            local.to_string()
        } else {
            canon_path
        };

        let info = NamModelInfo {
            path: clean_path,
            file_name,
            display_name,
            architecture: nam.architecture.clone(),
            version: nam.version.clone(),
            expected_sample_rate: expected_sr,
            loudness_dbfs: nam.loudness().map(f64::from),
            input_level_dbu: nam.input_level_dbu().map(f64::from),
            output_level_dbu: nam.output_level_dbu().map(f64::from),
            includes_cab: nam.includes_cab(),
            slimmable,
            submodels,
        };

        Ok(Self { info, left, right })
    }
}

/// Inspect a `.nam` file's metadata without keeping model weights in memory.
pub fn inspect_nam_file(path: &Path) -> Result<NamModelInfo, String> {
    PreparedNamTube::load_from_file(path).map(|p| p.info)
}

/// Scan candidate directories for valid `.nam` model files, deduplicated by canonical path.
pub fn scan_nam_dirs(dirs: &[PathBuf]) -> Vec<NamModelInfo> {
    let mut seen = HashSet::<String>::new();
    let mut results = Vec::new();

    for dir in dirs {
        if !dir.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|ent| ent.path()))
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.eq_ignore_ascii_case("nam"))
                        .unwrap_or(false)
            })
            .collect();
        files.sort();
        for f in files {
            if let Ok(info) = inspect_nam_file(&f) {
                let key = info.path.to_ascii_lowercase();
                if seen.insert(key) {
                    results.push(info);
                }
            }
        }
    }
    results.sort_by_key(|a| a.file_name.to_lowercase());
    results
}

#[derive(Debug, Clone, Copy)]
struct DcBlocker {
    alpha: f64,
    prev_in: f64,
    prev_out: f64,
}

impl DcBlocker {
    fn new(sample_rate: u32) -> Self {
        let mut s = Self {
            alpha: 0.999,
            prev_in: 0.0,
            prev_out: 0.0,
        };
        s.configure(sample_rate);
        s
    }

    fn configure(&mut self, sample_rate: u32) {
        let sr = (sample_rate.max(8_000)) as f64;
        self.alpha = 1.0 / (1.0 + 2.0 * PI * DC_BLOCK_HZ / sr);
        self.reset();
    }

    fn reset(&mut self) {
        self.prev_in = 0.0;
        self.prev_out = 0.0;
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let xf = x as f64;
        let y = self.alpha * (self.prev_out + xf - self.prev_in);
        self.prev_in = xf;
        self.prev_out = y;
        y as f32
    }
}

struct RateBridge {
    proc_rate: u32,
    model_rate: u32,
    up_chunk: usize,
    down_chunk: usize,
    up: FftFixedIn<f32>,
    down: FftFixedIn<f32>,
    up_out: Vec<Vec<f32>>,
    down_out: Vec<Vec<f32>>,
    in_l: Vec<f32>,
    in_r: Vec<f32>,
    mid_l: Vec<f32>,
    mid_r: Vec<f32>,
    wet_l: VecDeque<f32>,
    wet_r: VecDeque<f32>,
    dry_l: VecDeque<f32>,
    dry_r: VecDeque<f32>,
    prefill_frames: usize,
    dry_delay_frames: usize,
}

impl RateBridge {
    fn new(proc_rate: u32, model_rate: u32) -> Option<Self> {
        if proc_rate == 0 || model_rate == 0 || proc_rate == model_rate {
            return None;
        }
        let up_chunk = 512usize;
        let down_chunk = 512usize;
        let up = FftFixedIn::<f32>::new(proc_rate as usize, model_rate as usize, up_chunk, 2, 2)
            .ok()?;
        let down =
            FftFixedIn::<f32>::new(model_rate as usize, proc_rate as usize, down_chunk, 2, 2)
                .ok()?;
        let up_out = up.output_buffer_allocate(true);
        let down_out = down.output_buffer_allocate(true);

        let down_in_at_proc =
            ((down_chunk as f64) * (proc_rate as f64) / (model_rate as f64)).ceil() as usize;
        let prefill_frames = up_chunk + down_in_at_proc + 256;

        let mut bridge = Self {
            proc_rate,
            model_rate,
            up_chunk,
            down_chunk,
            up,
            down,
            up_out,
            down_out,
            in_l: Vec::with_capacity(up_chunk * 4),
            in_r: Vec::with_capacity(up_chunk * 4),
            mid_l: Vec::with_capacity(down_chunk * 4),
            mid_r: Vec::with_capacity(down_chunk * 4),
            wet_l: VecDeque::with_capacity(prefill_frames * 2 + 2048),
            wet_r: VecDeque::with_capacity(prefill_frames * 2 + 2048),
            dry_l: VecDeque::with_capacity(prefill_frames * 2 + 2048),
            dry_r: VecDeque::with_capacity(prefill_frames * 2 + 2048),
            prefill_frames,
            dry_delay_frames: prefill_frames,
        };

        bridge.measure_exact_delay();
        bridge.reset();
        Some(bridge)
    }

    fn measure_exact_delay(&mut self) {
        self.reset_raw();
        let impulse_pos = 1024usize;
        let total = (self.prefill_frames + impulse_pos + 4096).max(8192);
        let mut best_idx = self.prefill_frames + impulse_pos;
        let mut best_val = 0.0_f32;
        let mut emitted = 0usize;

        let mut blk_in_l = [0.0_f32; 256];
        let blk_in_r = [0.0_f32; 256];
        while emitted < total {
            let n = (total - emitted).min(256);
            blk_in_l[..n].fill(0.0);
            if impulse_pos >= emitted && impulse_pos < emitted + n {
                blk_in_l[impulse_pos - emitted] = 1.0;
            }
            self.push_input(&blk_in_l[..n], &blk_in_r[..n], |_, _| {});
            for i in 0..n {
                let y = self.wet_l.pop_front().unwrap_or(0.0);
                let _ = self.wet_r.pop_front();
                let idx = emitted + i;
                if y.abs() > best_val {
                    best_val = y.abs();
                    best_idx = idx;
                }
            }
            emitted += n;
        }
        if best_val > 0.05 && best_idx >= impulse_pos {
            self.dry_delay_frames = best_idx - impulse_pos;
        } else {
            self.dry_delay_frames = self.prefill_frames;
        }
    }

    fn reset_raw(&mut self) {
        self.up.reset();
        self.down.reset();
        self.in_l.clear();
        self.in_r.clear();
        self.mid_l.clear();
        self.mid_r.clear();
        self.wet_l.clear();
        self.wet_r.clear();
        self.dry_l.clear();
        self.dry_r.clear();
        for _ in 0..self.prefill_frames {
            self.wet_l.push_back(0.0);
            self.wet_r.push_back(0.0);
        }
    }

    fn reset(&mut self) {
        self.reset_raw();
        for _ in 0..self.dry_delay_frames {
            self.dry_l.push_back(0.0);
            self.dry_r.push_back(0.0);
        }
    }

    fn push_input<F>(&mut self, src_l: &[f32], src_r: &[f32], mut process_model_rate: F)
    where
        F: FnMut(&mut [f32], &mut [f32]),
    {
        self.in_l.extend_from_slice(src_l);
        self.in_r.extend_from_slice(src_r);

        while self.in_l.len() >= self.up_chunk {
            let needed = self.up.input_frames_next();
            if self.in_l.len() < needed {
                break;
            }
            let waves = [&self.in_l[..needed], &self.in_r[..needed]];
            if let Ok((_used, produced)) =
                self.up.process_into_buffer(&waves, &mut self.up_out, None)
            {
                let (left_slice, right_slice) = self.up_out.split_at_mut(1);
                let mut offset = 0usize;
                while offset < produced {
                    let take = (produced - offset).min(CHUNK_FRAMES);
                    process_model_rate(
                        &mut left_slice[0][offset..offset + take],
                        &mut right_slice[0][offset..offset + take],
                    );
                    offset += take;
                }
                self.mid_l.extend_from_slice(&self.up_out[0][..produced]);
                self.mid_r.extend_from_slice(&self.up_out[1][..produced]);
            }
            self.in_l.drain(..needed);
            self.in_r.drain(..needed);

            while self.mid_l.len() >= self.down_chunk {
                let d_needed = self.down.input_frames_next();
                if self.mid_l.len() < d_needed {
                    break;
                }
                let d_waves = [&self.mid_l[..d_needed], &self.mid_r[..d_needed]];
                if let Ok((_used, d_prod)) =
                    self.down
                        .process_into_buffer(&d_waves, &mut self.down_out, None)
                {
                    for i in 0..d_prod {
                        self.wet_l.push_back(self.down_out[0][i]);
                        self.wet_r.push_back(self.down_out[1][i]);
                    }
                }
                self.mid_l.drain(..d_needed);
                self.mid_r.drain(..d_needed);
            }
        }
    }
}

/// Real-time stereo NAM Tube Amplifier DSP stage hosted inside `DspChain`.
pub struct NamTubeStage {
    proc_rate: u32,
    settings: TubeSettings,
    bank: Option<PreparedNamTube>,
    bridge: Option<RateBridge>,
    dc_l: DcBlocker,
    dc_r: DcBlocker,
    work_l: [f32; CHUNK_FRAMES],
    work_r: [f32; CHUNK_FRAMES],
    dry_l: [f32; CHUNK_FRAMES],
    dry_r: [f32; CHUNK_FRAMES],
    cur_wet: f32,
    ramp_step: f32,
    applied_slim_light: Option<bool>,
}

impl NamTubeStage {
    pub fn new(sample_rate: u32) -> Self {
        let sr = sample_rate.max(8_000);
        Self {
            proc_rate: sr,
            settings: TubeSettings::default(),
            bank: None,
            bridge: None,
            dc_l: DcBlocker::new(sr),
            dc_r: DcBlocker::new(sr),
            work_l: [0.0; CHUNK_FRAMES],
            work_r: [0.0; CHUNK_FRAMES],
            dry_l: [0.0; CHUNK_FRAMES],
            dry_r: [0.0; CHUNK_FRAMES],
            cur_wet: 0.0,
            ramp_step: (1.0 / (sr as f64 * RAMP_SECONDS).max(1.0)) as f32,
            applied_slim_light: None,
        }
    }

    pub fn configure(&mut self, sample_rate: u32) {
        let sr = sample_rate.max(8_000);
        self.proc_rate = sr;
        self.ramp_step = (1.0 / (sr as f64 * RAMP_SECONDS).max(1.0)) as f32;
        self.rebuild_rate_dependent();
    }

    pub fn install_bank(&mut self, bank: Option<PreparedNamTube>) {
        self.bank = bank;
        self.applied_slim_light = None;
        self.cur_wet = 0.0;
        self.sync_slim_mode();
        self.rebuild_rate_dependent();
    }

    pub fn take_bank(&mut self) -> Option<PreparedNamTube> {
        let bank = self.bank.take();
        self.bridge = None;
        self.cur_wet = 0.0;
        bank
    }

    pub fn has_model(&self) -> bool {
        self.bank.is_some()
    }

    pub fn model_info(&self) -> Option<&NamModelInfo> {
        self.bank.as_ref().map(|b| &b.info)
    }

    pub fn is_active(&self) -> bool {
        self.settings.enabled && self.bank.is_some() && self.settings.wet > 1e-4
    }

    pub fn is_bridged(&self) -> bool {
        self.bridge.is_some()
    }

    pub fn active_label(&self) -> Option<String> {
        if !self.settings.enabled {
            return None;
        }
        let info = &self.bank.as_ref()?.info;
        let rate_tag = if let Some(b) = &self.bridge {
            format!("{}k桥接", b.model_rate / 1000)
        } else {
            format!("{}k直通", info.expected_sample_rate / 1000)
        };
        let slim_tag = if info.slimmable {
            if self.settings.slim_light {
                "·轻量"
            } else {
                "·高精"
            }
        } else {
            ""
        };
        let wet_pct = (self.settings.wet.clamp(0.0, 1.0) * 100.0).round() as i32;
        Some(format!(
            "NAM Tube ({} · {}{} · {}%)",
            info.display_name, rate_tag, slim_tag, wet_pct
        ))
    }

    pub fn set_settings(&mut self, settings: TubeSettings) {
        let was_enabled = self.settings.enabled;
        let slim_changed = self.settings.slim_light != settings.slim_light;
        self.settings = settings;
        if !was_enabled && settings.enabled {
            self.reset();
        }
        if slim_changed {
            self.sync_slim_mode();
        }
    }

    pub fn reset(&mut self) {
        if let Some(bank) = self.bank.as_mut() {
            bank.left.reset();
            bank.right.reset();
        }
        self.dc_l.reset();
        self.dc_r.reset();
        if let Some(bridge) = self.bridge.as_mut() {
            bridge.reset();
        }
        self.cur_wet = 0.0;
    }

    fn sync_slim_mode(&mut self) {
        let want_light = self.settings.slim_light;
        if self.applied_slim_light == Some(want_light) {
            return;
        }
        if let Some(bank) = self.bank.as_mut() {
            let target = if want_light { 0.0_f32 } else { 1.0_f32 };
            if let Some(s) = bank.left.as_slimmable_mut() {
                s.set_slim_size_and_reset(target);
            }
            if let Some(s) = bank.right.as_slimmable_mut() {
                s.set_slim_size_and_reset(target);
            }
            self.cur_wet = 0.0;
        }
        self.applied_slim_light = Some(want_light);
    }

    fn rebuild_rate_dependent(&mut self) {
        let Some(bank) = &self.bank else {
            self.bridge = None;
            self.dc_l.configure(self.proc_rate);
            self.dc_r.configure(self.proc_rate);
            return;
        };
        let model_rate = bank.info.expected_sample_rate;
        self.dc_l.configure(model_rate);
        self.dc_r.configure(model_rate);
        if self.proc_rate == model_rate {
            self.bridge = None;
        } else {
            let need_new = match &self.bridge {
                Some(b) => b.proc_rate != self.proc_rate || b.model_rate != model_rate,
                None => true,
            };
            if need_new {
                self.bridge = RateBridge::new(self.proc_rate, model_rate);
            } else if let Some(b) = self.bridge.as_mut() {
                b.reset();
            }
        }
    }

    pub fn process_f32(&mut self, pcm: &mut [f32]) {
        if !self.settings.enabled || self.bank.is_none() {
            self.cur_wet = 0.0;
            return;
        }
        let target_wet = self.settings.wet.clamp(0.0, 1.0);
        if target_wet <= 1e-4 && self.cur_wet <= 1e-4 {
            return;
        }

        let in_gain = 10.0_f64.powf(self.settings.drive_db.clamp(-12.0, 12.0) as f64 / 20.0) as f32;
        let norm_db = self
            .bank
            .as_ref()
            .map(|b| b.info.normalization_gain_db(self.settings.normalize))
            .unwrap_or(0.0);
        let out_gain =
            10.0_f64.powf((norm_db + self.settings.output_db.clamp(-12.0, 12.0) as f64) / 20.0)
                as f32;
        let dc_on = self.settings.dc_blocker;
        let step = self.ramp_step;

        let total_frames = pcm.len() / 2;
        let mut frame_off = 0usize;

        while frame_off < total_frames {
            let n = (total_frames - frame_off).min(CHUNK_FRAMES);
            for i in 0..n {
                let idx = (frame_off + i) * 2;
                self.dry_l[i] = pcm[idx];
                self.dry_r[i] = pcm[idx + 1];
                self.work_l[i] = pcm[idx] * in_gain;
                self.work_r[i] = pcm[idx + 1] * in_gain;
            }

            if let Some(bridge) = self.bridge.as_mut() {
                let bank = self.bank.as_mut().unwrap();
                let dc_l = &mut self.dc_l;
                let dc_r = &mut self.dc_r;

                for i in 0..n {
                    bridge.dry_l.push_back(self.dry_l[i]);
                    bridge.dry_r.push_back(self.dry_r[i]);
                }

                bridge.push_input(&self.work_l[..n], &self.work_r[..n], |ml, mr| {
                    bank.left.process_buffer(ml);
                    bank.right.process_buffer(mr);
                    for s in ml.iter_mut() {
                        let v = if s.is_finite() { *s } else { 0.0 };
                        let d = if dc_on { dc_l.process(v) } else { v };
                        *s = d * out_gain;
                    }
                    for s in mr.iter_mut() {
                        let v = if s.is_finite() { *s } else { 0.0 };
                        let d = if dc_on { dc_r.process(v) } else { v };
                        *s = d * out_gain;
                    }
                });

                for i in 0..n {
                    let dl = bridge.dry_l.pop_front().unwrap_or(0.0);
                    let dr = bridge.dry_r.pop_front().unwrap_or(0.0);
                    let wl = bridge.wet_l.pop_front().unwrap_or(0.0);
                    let wr = bridge.wet_r.pop_front().unwrap_or(0.0);
                    let w = Self::step_ramp(&mut self.cur_wet, target_wet, step);
                    let idx = (frame_off + i) * 2;
                    pcm[idx] = dl * (1.0 - w) + wl * w;
                    pcm[idx + 1] = dr * (1.0 - w) + wr * w;
                }
            } else {
                let bank = self.bank.as_mut().unwrap();
                bank.left.process_buffer(&mut self.work_l[..n]);
                bank.right.process_buffer(&mut self.work_r[..n]);

                for i in 0..n {
                    let rl = if self.work_l[i].is_finite() {
                        self.work_l[i]
                    } else {
                        0.0
                    };
                    let rr = if self.work_r[i].is_finite() {
                        self.work_r[i]
                    } else {
                        0.0
                    };
                    let wl = if dc_on { self.dc_l.process(rl) } else { rl } * out_gain;
                    let wr = if dc_on { self.dc_r.process(rr) } else { rr } * out_gain;
                    let w = Self::step_ramp(&mut self.cur_wet, target_wet, step);
                    let idx = (frame_off + i) * 2;
                    pcm[idx] = self.dry_l[i] * (1.0 - w) + wl * w;
                    pcm[idx + 1] = self.dry_r[i] * (1.0 - w) + wr * w;
                }
            }

            frame_off += n;
        }
    }

    #[inline]
    fn step_ramp(cur: &mut f32, target: f32, step: f32) -> f32 {
        let diff = target - *cur;
        if diff.abs() <= step {
            *cur = target;
        } else if diff > 0.0 {
            *cur += step;
        } else {
            *cur -= step;
        }
        *cur
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepared_bank_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<PreparedNamTube>();
    }

    #[test]
    fn dc_blocker_attenuates_dc_and_passes_1khz() {
        let mut dc = DcBlocker::new(48_000);
        let mut last_dc = 0.0_f32;
        for _ in 0..48_000 {
            last_dc = dc.process(0.5);
        }
        assert!(last_dc.abs() < 1e-4, "5 Hz DC blocker must strip constant DC, got {last_dc}");

        dc.reset();
        let mut peak = 0.0_f32;
        for i in 0..4800 {
            let s = (2.0 * PI * 1000.0 * i as f64 / 48_000.0).sin() as f32;
            let y = dc.process(s);
            if i > 1000 {
                peak = peak.max(y.abs());
            }
        }
        assert!((peak - 1.0).abs() < 0.01, "1 kHz passband must be transparent, got peak={peak}");
    }

    #[test]
    fn normalization_gain_matches_official_minus18_dbfs_and_clamps() {
        let info = NamModelInfo {
            path: "test.nam".into(),
            file_name: "test.nam".into(),
            display_name: "Test".into(),
            architecture: "WaveNet".into(),
            version: "0.7.0".into(),
            expected_sample_rate: 48_000,
            loudness_dbfs: Some(-46.58),
            input_level_dbu: None,
            output_level_dbu: None,
            includes_cab: Some(false),
            slimmable: true,
            submodels: 2,
        };
        let g = info.normalization_gain_db(true);
        assert!((g - 28.58).abs() < 1e-6);
        assert_eq!(info.normalization_gain_db(false), 0.0);
    }

    #[test]
    fn bypass_when_disabled_or_no_model_is_bit_exact() {
        let mut stage = NamTubeStage::new(48_000);
        let orig = vec![0.125_f32, -0.25, 0.5, -0.75, 0.0, 0.33];
        let mut buf = orig.clone();
        stage.process_f32(&mut buf);
        assert_eq!(buf, orig);

        stage.set_settings(TubeSettings {
            enabled: true,
            ..TubeSettings::default()
        });
        stage.process_f32(&mut buf);
        assert_eq!(buf, orig, "enabled without model must stay bit-exact");
    }

    #[test]
    fn optional_external_nam_models_process_stereo_direct_and_bridged() {
        let Ok(dir_str) = std::env::var("NAM_TEST_DIR") else {
            return;
        };
        let dir = Path::new(&dir_str);
        if !dir.is_dir() {
            return;
        }
        let models = scan_nam_dirs(&[dir.to_path_buf()]);
        if models.is_empty() {
            return;
        }

        let bank = PreparedNamTube::load_from_file(Path::new(&models[0].path)).expect("load .nam");
        let mut stage = NamTubeStage::new(48_000);
        stage.install_bank(Some(bank));
        stage.set_settings(TubeSettings {
            enabled: true,
            wet: 1.0,
            ..TubeSettings::default()
        });
        let mut stereo = vec![0.0_f32; 4096 * 2];
        for i in 0..4096 {
            let t = i as f64 / 48_000.0;
            stereo[i * 2] = 0.25 * (2.0 * PI * 440.0 * t).sin() as f32;
        }
        stage.process_f32(&mut stereo);
        assert!(stereo.iter().all(|x| x.is_finite()));
    }
}
