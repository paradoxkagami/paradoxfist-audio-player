//! Pure-Rust NAM (Neural Amp Modeler) tube amp stage host.
//!
//! Uses `nam-rs` (MIT) to run user-supplied `.nam` captures without bundling any
//! proprietary model weights. All model parsing, runtime initialization, and
//! warm-up happen off the audio thread via [`load_model_file`]. The audio thread
//! only holds a [`TubeStage`] and runs lock-free, allocation-free block processing:
//!
//!   input gain -> stereo L/R mono-state inference -> 5 Hz DC blocker
//!     -> optional -18 dBFS loudness normalization + output gain
//!     -> click-free wet/dry mix (with NaN/Inf protection)

use nam_rs::{Model, NamModel};
use serde::{Deserialize, Serialize};
use std::f64::consts::PI;
use std::path::{Component, Path, PathBuf};
use thiserror::Error;

pub const TUBE_CHUNK_FRAMES: usize = 512;
const DC_BLOCK_HZ: f64 = 5.0;
const NORM_TARGET_DBFS: f32 = -18.0;
const FADE_MS: f64 = 18.0;

#[derive(Debug, Error)]
pub enum TubeError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Model load failed: {0}")]
    Load(String),
    #[error("Runtime init failed: {0}")]
    Runtime(String),
    #[error("Invalid model file: {0}")]
    InvalidFile(String),
}

#[inline]
fn db_to_lin(db: f32) -> f64 {
    if db <= -100.0 {
        0.0
    } else {
        10.0_f64.powf(db as f64 / 20.0)
    }
}

/// User-configurable host parameters for the NAM tube stage (`Copy` for fast engine snapshots).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TubeSettings {
    pub enabled: bool,
    /// Input drive into the neural model, clamped to [-24.0, +24.0] dB.
    pub input_gain_db: f32,
    /// Output makeup/trim gain, clamped to [-24.0, +24.0] dB.
    pub output_gain_db: f32,
    /// Applies `(-18.0 - metadata.loudness_dbfs)` when loudness metadata is present.
    pub loudness_normalize: bool,
    /// SlimmableContainer submodel selector in [0.0, 1.0] (0.0 = lightest, 1.0 = heaviest).
    pub slim: f32,
    /// Wet/dry mix in [0.0, 1.0].
    pub wet: f32,
}

impl Default for TubeSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            input_gain_db: 0.0,
            output_gain_db: 0.0,
            loudness_normalize: true,
            slim: 1.0,
            wet: 1.0,
        }
    }
}

impl TubeSettings {
    pub fn sanitized(mut self) -> Self {
        self.input_gain_db = self.input_gain_db.clamp(-24.0, 24.0);
        self.output_gain_db = self.output_gain_db.clamp(-24.0, 24.0);
        self.slim = self.slim.clamp(0.0, 1.0);
        self.wet = self.wet.clamp(0.0, 1.0);
        self
    }
}

/// Safe metadata snapshot returned to the UI (no raw host filesystem paths).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TubeModelInfo {
    pub id: String,
    pub display_name: String,
    pub architecture: String,
    pub file_version: String,
    pub expected_sample_rate: u32,
    pub loudness_dbfs: Option<f32>,
    pub norm_compensation_db: f32,
    pub includes_cab: Option<bool>,
    pub slimmable_submodels: Option<usize>,
}

/// Entry listed from the portable `models/` directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TubeModelEntry {
    pub id: String,
    pub file_name: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TubeStatus {
    pub active_model: Option<TubeModelInfo>,
    pub loading: bool,
    /// Short machine/human status summary: `"no_model"`, `"ready"`, `"bypass_rate"`, `"bypass_direct"`, `"loading"`, `"error"`.
    pub state: String,
    pub message: String,
    pub last_error: Option<String>,
    pub models_dir_available: bool,
}

impl Default for TubeStatus {
    fn default() -> Self {
        Self {
            active_model: None,
            loading: false,
            state: "no_model".into(),
            message: "未加载 .nam 模型".into(),
            last_error: None,
            models_dir_available: false,
        }
    }
}

/// One-pole 5 Hz high-pass DC blocker matching the official NAM plugin host convention.
#[derive(Debug, Clone, Copy)]
struct DcBlocker5Hz {
    alpha: f64,
    prev_x: f64,
    prev_y: f64,
}

impl DcBlocker5Hz {
    fn new(sample_rate: u32) -> Self {
        let mut s = Self {
            alpha: 0.999,
            prev_x: 0.0,
            prev_y: 0.0,
        };
        s.configure(sample_rate);
        s
    }

    fn configure(&mut self, sample_rate: u32) {
        let fs = sample_rate.max(8_000) as f64;
        self.alpha = 1.0 / (1.0 + (2.0 * PI * DC_BLOCK_HZ) / fs);
        self.reset();
    }

    fn reset(&mut self) {
        self.prev_x = 0.0;
        self.prev_y = 0.0;
    }

    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        let y = self.alpha * (self.prev_y + x - self.prev_x);
        self.prev_x = x;
        self.prev_y = y;
        y
    }
}

/// Fully parsed and initialized dual-mono NAM runtime bank created off the audio thread.
pub struct PreparedTubeBank {
    left: Model,
    right: Model,
    info: TubeModelInfo,
    last_slim: f32,
}

impl PreparedTubeBank {
    pub fn info(&self) -> &TubeModelInfo {
        &self.info
    }

    pub fn reset(&mut self) {
        self.left.reset();
        self.right.reset();
    }

    fn set_slim(&mut self, slim: f32) {
        let clamped = slim.clamp(0.0, 1.0);
        if (clamped - self.last_slim).abs() < 1e-4 {
            return;
        }
        self.last_slim = clamped;
        if let Some(s) = self.left.as_slimmable_mut() {
            s.set_slim_size_and_reset(clamped);
        }
        if let Some(s) = self.right.as_slimmable_mut() {
            s.set_slim_size_and_reset(clamped);
        }
    }
}

/// Validates a model filename/id from a managed `models/` directory (blocks path traversal).
pub fn resolve_managed_model_path(models_dir: &Path, model_id: &str) -> Result<PathBuf, TubeError> {
    let rel = Path::new(model_id);
    if rel.is_absolute() || model_id.is_empty() {
        return Err(TubeError::InvalidFile("invalid model identifier".into()));
    }
    for comp in rel.components() {
        match comp {
            Component::Normal(_) => {}
            _ => return Err(TubeError::InvalidFile("path traversal rejected".into())),
        }
    }
    let dir_canon = std::fs::canonicalize(models_dir)?;
    let candidate = models_dir.join(rel);
    let canon = std::fs::canonicalize(&candidate)?;
    if !canon.starts_with(&dir_canon) || !canon.is_file() {
        return Err(TubeError::InvalidFile("model path outside models directory".into()));
    }
    let is_nam = canon
        .extension()
        .and_then(|e| e.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("nam"))
        .unwrap_or(false);
    if !is_nam {
        return Err(TubeError::InvalidFile("only .nam files are allowed".into()));
    }
    Ok(canon)
}

/// Lists all `.nam` model files inside `models_dir`, sorted alphabetically.
pub fn list_models_in_dir(models_dir: &Path) -> Vec<TubeModelEntry> {
    let Ok(rd) = std::fs::read_dir(models_dir) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for item in rd.flatten() {
        let path = item.path();
        if !path.is_file() {
            continue;
        }
        let is_nam = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|ext| ext.eq_ignore_ascii_case("nam"))
            .unwrap_or(false);
        if !is_nam {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let size_bytes = item.metadata().map(|m| m.len()).unwrap_or(0);
        entries.push(TubeModelEntry {
            id: file_name.to_string(),
            file_name: file_name.to_string(),
            size_bytes,
        });
    }
    entries.sort_by_key(|a| a.file_name.to_lowercase());
    entries
}

/// Parses and initializes a dual-mono [`PreparedTubeBank`] from a `.nam` file.
///
/// Always call this off the real-time audio thread.
pub fn load_model_file(path: &Path, initial_slim: f32) -> Result<PreparedTubeBank, TubeError> {
    let is_nam = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("nam"))
        .unwrap_or(false);
    if !is_nam {
        return Err(TubeError::InvalidFile("file extension must be .nam".into()));
    }
    let nam = NamModel::from_file(path).map_err(|e| TubeError::Load(e.to_string()))?;
    build_bank_from_nam(
        &nam,
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("model.nam")
            .to_string(),
        initial_slim,
    )
}

/// Builds a dual-mono [`PreparedTubeBank`] from an in-memory `.nam` JSON string (useful for tests).
pub fn load_model_json(
    json: &str,
    label: &str,
    initial_slim: f32,
) -> Result<PreparedTubeBank, TubeError> {
    let nam = NamModel::from_json_str(json).map_err(|e| TubeError::Load(e.to_string()))?;
    build_bank_from_nam(&nam, label.to_string(), initial_slim)
}

fn build_bank_from_nam(
    nam: &NamModel,
    file_label: String,
    initial_slim: f32,
) -> Result<PreparedTubeBank, TubeError> {
    let mut left = Model::from_nam(nam).map_err(|e| TubeError::Runtime(e.to_string()))?;
    let mut right = Model::from_nam(nam).map_err(|e| TubeError::Runtime(e.to_string()))?;

    let slim_val = initial_slim.clamp(0.0, 1.0);
    let slimmable_submodels = left.as_slimmable_mut().map(|s| {
        let len = s.len();
        s.set_slim_size_and_reset(slim_val);
        len
    });
    if let Some(s) = right.as_slimmable_mut() {
        s.set_slim_size_and_reset(slim_val);
    }

    let raw_rate = left.expected_sample_rate();
    let expected_sample_rate = if raw_rate.is_finite() && raw_rate > 0.0 {
        raw_rate.round() as u32
    } else {
        48_000
    };

    let loudness_dbfs = nam.loudness().filter(|v| v.is_finite());
    let norm_compensation_db = loudness_dbfs
        .map(|l| (NORM_TARGET_DBFS - l).clamp(-36.0, 48.0))
        .unwrap_or(0.0);

    let display_name = nam
        .metadata_typed()
        .name
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| {
            Path::new(&file_label)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&file_label)
                .to_string()
        });

    // Brief zero-input prewarm off the audio thread to prime internal buffers / caches.
    let mut warm = [0.0_f32; 256];
    left.process_buffer(&mut warm);
    if warm.iter().any(|x| !x.is_finite()) {
        return Err(TubeError::Runtime(
            "model produced non-finite values during prewarm".into(),
        ));
    }
    right.process_buffer(&mut warm);
    left.reset();
    right.reset();

    let info = TubeModelInfo {
        id: file_label,
        display_name,
        architecture: nam.architecture.to_string(),
        file_version: nam.version.clone(),
        expected_sample_rate,
        loudness_dbfs,
        norm_compensation_db,
        includes_cab: nam.includes_cab(),
        slimmable_submodels,
    };

    Ok(PreparedTubeBank {
        left,
        right,
        info,
        last_slim: slim_val,
    })
}

/// Real-time stereo NAM tube stage hosted by the audio engine thread.
pub struct TubeStage {
    sample_rate: u32,
    settings: TubeSettings,
    bank: Option<PreparedTubeBank>,
    dc_l: DcBlocker5Hz,
    dc_r: DcBlocker5Hz,
    // Pre-allocated scratch buffers (zero heap allocation in hot path)
    dry_l: Vec<f32>,
    dry_r: Vec<f32>,
    buf_l: Vec<f32>,
    buf_r: Vec<f32>,
    // Click-free parameter smoothing
    wet_smooth: f64,
    in_gain_smooth: f64,
    out_gain_smooth: f64,
    fade_alpha: f64,
    non_finite_tripped: bool,
}

impl TubeStage {
    pub fn new(sample_rate: u32) -> Self {
        let fs = sample_rate.max(8_000);
        let mut s = Self {
            sample_rate: fs,
            settings: TubeSettings::default(),
            bank: None,
            dc_l: DcBlocker5Hz::new(fs),
            dc_r: DcBlocker5Hz::new(fs),
            dry_l: vec![0.0; TUBE_CHUNK_FRAMES],
            dry_r: vec![0.0; TUBE_CHUNK_FRAMES],
            buf_l: vec![0.0; TUBE_CHUNK_FRAMES],
            buf_r: vec![0.0; TUBE_CHUNK_FRAMES],
            wet_smooth: 0.0,
            in_gain_smooth: 1.0,
            out_gain_smooth: 1.0,
            fade_alpha: 0.01,
            non_finite_tripped: false,
        };
        s.configure(fs);
        s
    }

    pub fn configure(&mut self, sample_rate: u32) {
        let fs = sample_rate.max(8_000);
        self.sample_rate = fs;
        self.dc_l.configure(fs);
        self.dc_r.configure(fs);
        self.fade_alpha = 1.0 - (-1.0 / (fs as f64 * (FADE_MS / 1000.0))).exp();
        self.reset();
    }

    pub fn reset(&mut self) {
        if let Some(bank) = self.bank.as_mut() {
            bank.reset();
        }
        self.dc_l.reset();
        self.dc_r.reset();
        self.wet_smooth = 0.0;
        self.in_gain_smooth = db_to_lin(self.settings.input_gain_db);
        self.out_gain_smooth = self.target_output_gain();
        self.non_finite_tripped = false;
    }

    pub fn apply_settings(&mut self, settings: TubeSettings) {
        let next = settings.sanitized();
        let was_enabled = self.settings.enabled;
        self.settings = next;
        if let Some(bank) = self.bank.as_mut() {
            bank.set_slim(next.slim);
        }
        if !was_enabled && next.enabled {
            if let Some(bank) = self.bank.as_mut() {
                bank.reset();
            }
            self.dc_l.reset();
            self.dc_r.reset();
            self.wet_smooth = 0.0;
            self.non_finite_tripped = false;
        }
    }

    pub fn settings(&self) -> TubeSettings {
        self.settings
    }

    pub fn active_model(&self) -> Option<&TubeModelInfo> {
        self.bank.as_ref().map(|b| b.info())
    }

    pub fn has_model(&self) -> bool {
        self.bank.is_some()
    }

    pub fn rate_matches(&self) -> bool {
        self.bank
            .as_ref()
            .map(|b| b.info.expected_sample_rate == self.sample_rate)
            .unwrap_or(false)
    }

    pub fn is_active(&self) -> bool {
        self.settings.enabled && self.rate_matches() && !self.non_finite_tripped
    }

    pub fn non_finite_tripped(&self) -> bool {
        self.non_finite_tripped
    }

    /// Replaces the currently active runtime bank and returns the old one so callers
    /// can drop it outside the real-time processing loop if desired.
    pub fn swap_bank(&mut self, mut next: Option<PreparedTubeBank>) -> Option<PreparedTubeBank> {
        if let Some(bank) = next.as_mut() {
            bank.set_slim(self.settings.slim);
            bank.reset();
        }
        let prev = std::mem::replace(&mut self.bank, next);
        self.dc_l.reset();
        self.dc_r.reset();
        self.wet_smooth = 0.0;
        self.out_gain_smooth = self.target_output_gain();
        self.non_finite_tripped = false;
        prev
    }

    /// Returns a concise signal-path label for telemetry.
    pub fn signal_path_label(&self, direct_source: bool) -> Option<String> {
        if !self.settings.enabled {
            return None;
        }
        if direct_source {
            return None;
        }
        let Some(bank) = self.bank.as_ref() else {
            return Some("NAM(No Model)".into());
        };
        if self.non_finite_tripped {
            return Some("NAM(Bypass: NaN)".into());
        }
        if bank.info.expected_sample_rate != self.sample_rate {
            return Some(format!(
                "NAM(Bypass: {:.1}k≠{:.1}k)",
                self.sample_rate as f64 / 1000.0,
                bank.info.expected_sample_rate as f64 / 1000.0
            ));
        }
        let mode = if self.settings.loudness_normalize && bank.info.loudness_dbfs.is_some() {
            "Norm"
        } else {
            "Raw"
        };
        if bank.info.slimmable_submodels.is_some() {
            Some(format!(
                "NAM({} · {} · s={:.2})",
                bank.info.display_name, mode, self.settings.slim
            ))
        } else {
            Some(format!("NAM({} · {})", bank.info.display_name, mode))
        }
    }

    fn target_output_gain(&self) -> f64 {
        let norm_db = if self.settings.loudness_normalize {
            self.bank
                .as_ref()
                .map(|b| b.info.norm_compensation_db)
                .unwrap_or(0.0)
        } else {
            0.0
        };
        db_to_lin(self.settings.output_gain_db + norm_db)
    }

    /// Processes interleaved stereo `f32` PCM in place without heap allocations.
    /// Does not perform final clamping (left to `DspChain::process_post_eq_f32`).
    pub fn process_f32(&mut self, pcm: &mut [f32]) {
        if pcm.len() < 2 {
            return;
        }
        let active = self.is_active();
        if !active && self.wet_smooth < 1e-5 {
            self.wet_smooth = 0.0;
            return;
        }
        let target_wet = if active {
            self.settings.wet as f64
        } else {
            0.0
        };
        let target_in = db_to_lin(self.settings.input_gain_db);
        let target_out = self.target_output_gain();
        let alpha = self.fade_alpha;

        let Some(bank) = self.bank.as_mut() else {
            self.wet_smooth = 0.0;
            return;
        };

        let (frames, _) = pcm.as_chunks_mut::<2>();
        let mut offset = 0usize;
        while offset < frames.len() {
            let chunk_len = (frames.len() - offset).min(TUBE_CHUNK_FRAMES);
            let chunk = &mut frames[offset..offset + chunk_len];

            for (i, frame) in chunk.iter().enumerate() {
                self.in_gain_smooth += alpha * (target_in - self.in_gain_smooth);
                let l = frame[0];
                let r = frame[1];
                self.dry_l[i] = l;
                self.dry_r[i] = r;
                self.buf_l[i] = (l as f64 * self.in_gain_smooth) as f32;
                self.buf_r[i] = (r as f64 * self.in_gain_smooth) as f32;
            }

            bank.left.process_buffer(&mut self.buf_l[..chunk_len]);
            bank.right.process_buffer(&mut self.buf_r[..chunk_len]);

            let mut saw_non_finite = false;
            for (i, frame) in chunk.iter_mut().enumerate().take(chunk_len) {
                let raw_l = self.buf_l[i];
                let raw_r = self.buf_r[i];
                if !raw_l.is_finite() || !raw_r.is_finite() {
                    saw_non_finite = true;
                    break;
                }
                self.out_gain_smooth += alpha * (target_out - self.out_gain_smooth);
                self.wet_smooth += alpha * (target_wet - self.wet_smooth);

                let wet_l = self.dc_l.process(raw_l as f64) * self.out_gain_smooth;
                let wet_r = self.dc_r.process(raw_r as f64) * self.out_gain_smooth;
                let w = self.wet_smooth;
                frame[0] = (self.dry_l[i] as f64 * (1.0 - w) + wet_l * w) as f32;
                frame[1] = (self.dry_r[i] as f64 * (1.0 - w) + wet_r * w) as f32;
            }

            if saw_non_finite {
                // Restore dry signal cleanly and trip bypass guard so downstream audio never receives NaN/Inf.
                for (i, frame) in chunk.iter_mut().enumerate() {
                    frame[0] = self.dry_l[i];
                    frame[1] = self.dry_r[i];
                }
                self.non_finite_tripped = true;
                self.wet_smooth = 0.0;
                break;
            }

            offset += chunk_len;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal valid Linear FIR `.nam` JSON fixture (2-tap gain = [0.5, 0.0]) used strictly for unit tests.
    fn linear_test_model_json(gain: f32, sample_rate: u32, loudness: Option<f32>) -> String {
        let loud_field = match loudness {
            Some(l) => format!(r#""loudness": {l}"#),
            None => r#""loudness": null"#.to_string(),
        };
        format!(
            r#"{{
                "version": "0.5.4",
                "architecture": "Linear",
                "sample_rate": {sample_rate},
                "metadata": {{ "name": "TestLinear", {loud_field} }},
                "config": {{ "receptive_field": 2, "bias": false }},
                "weights": [{gain}, 0.0]
            }}"#
        )
    }

    #[test]
    fn loads_linear_model_and_matches_block_sizes() {
        let json = linear_test_model_json(0.5, 48_000, Some(-18.0));
        let mut bank_a = load_model_json(&json, "a.nam", 1.0).unwrap();
        let mut bank_b = load_model_json(&json, "b.nam", 1.0).unwrap();

        let src: Vec<f32> = (0..1536)
            .map(|i| (2.0 * PI * 440.0 * i as f64 / 48_000.0).sin() as f32 * 0.4)
            .collect();
        let mut out_a = src.clone();
        let mut out_b = src.clone();

        bank_a.left.process_buffer(&mut out_a);
        for chunk in out_b.chunks_mut(64) {
            bank_b.left.process_buffer(chunk);
        }
        for (x, y) in out_a.iter().zip(out_b.iter()) {
            assert!((x - y).abs() < 1e-6);
        }
        assert!(out_a.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn stereo_channels_stay_isolated_and_rate_mismatch_bypasses() {
        let json = linear_test_model_json(1.0, 48_000, Some(-18.0));
        let bank = load_model_json(&json, "lin.nam", 1.0).unwrap();

        // 1. Mismatched sample rate (44.1k vs 48k model) must bypass bit-exact.
        let mut stage_44k = TubeStage::new(44_100);
        stage_44k.swap_bank(Some(bank));
        stage_44k.apply_settings(TubeSettings {
            enabled: true,
            ..Default::default()
        });
        assert!(!stage_44k.is_active());
        let orig = vec![0.3_f32, 0.0, -0.5, 0.0, 0.25, 0.0];
        let mut buf_44k = orig.clone();
        stage_44k.process_f32(&mut buf_44k);
        assert_eq!(buf_44k, orig);

        // 2. Matched 48k stereo: signal only on L must produce zero bleed on R.
        let bank_48k = stage_44k.swap_bank(None);
        let mut stage_48k = TubeStage::new(48_000);
        stage_48k.swap_bank(bank_48k);
        stage_48k.apply_settings(TubeSettings {
            enabled: true,
            loudness_normalize: false,
            wet: 1.0,
            ..Default::default()
        });
        let mut stereo = vec![0.0_f32; 4096 * 2];
        for i in 0..4096 {
            stereo[i * 2] = (2.0 * PI * 440.0 * i as f64 / 48_000.0).sin() as f32 * 0.5;
            stereo[i * 2 + 1] = 0.0;
        }
        stage_48k.process_f32(&mut stereo);
        let max_r = stereo
            .as_chunks::<2>()
            .0
            .iter()
            .map(|f| f[1].abs())
            .fold(0.0_f32, f32::max);
        let max_l = stereo[4096..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|f| f[0].abs())
            .fold(0.0_f32, f32::max);
        assert!(max_r < 1e-7, "unexpected stereo crosstalk on R: {max_r}");
        assert!(max_l > 0.2, "expected active signal on L: {max_l}");
    }

    #[test]
    fn loudness_normalization_and_dc_blocker_work() {
        let json = linear_test_model_json(0.5, 48_000, Some(-24.0));
        let bank = load_model_json(&json, "norm.nam", 1.0).unwrap();
        // Target -18 dBFS - (-24 dBFS) = +6 dB
        assert!((bank.info().norm_compensation_db - 6.0).abs() < 1e-4);

        let mut dc = DcBlocker5Hz::new(48_000);
        let mut last = 0.0_f64;
        for _ in 0..48_000 {
            last = dc.process(0.5);
        }
        assert!(last.abs() < 0.05, "DC blocker should attenuate steady DC, got {last}");
    }

    #[test]
    fn rejects_invalid_json_and_path_traversal() {
        assert!(load_model_json("{not valid json", "bad.nam", 1.0).is_err());
        let tmp = std::env::temp_dir();
        assert!(resolve_managed_model_path(&tmp, "../secret.nam").is_err());
        assert!(resolve_managed_model_path(&tmp, "model.bin").is_err());
    }
}
