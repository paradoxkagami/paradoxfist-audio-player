pub mod dither;
pub mod dsd_to_pcm;
pub mod eq10;
pub mod hf_restore;
pub mod nam_tube;
pub mod vinyl;

use eq10::{Eq10Config, Equalizer10};
use hf_restore::{HfRestoreConfig, HfRestoreDsp};
use nam_tube::{NamModelInfo, NamTubeStage, PreparedNamTube, TubeSettings};
use serde::{Deserialize, Serialize};
use vinyl::{VinylDsp, VinylIntensity, VinylMode};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DspSettings {
    pub direct_source: bool,
    #[serde(default)]
    pub hf_restore: HfRestoreConfig,
    pub vinyl_enabled: bool,
    pub vinyl_mode: VinylMode,
    #[serde(default)]
    pub vinyl_intensity: VinylIntensity,
    #[serde(default)]
    pub tube: TubeSettings,
    pub eq: Eq10Config,
    /// Software volume in linear [0.0, 1.0], ignored in bit-perfect Direct Source / DoP mode.
    pub volume: f32,
}

impl Default for DspSettings {
    fn default() -> Self {
        Self {
            direct_source: false,
            hf_restore: HfRestoreConfig::default(),
            vinyl_enabled: false,
            vinyl_mode: VinylMode::Standard,
            vinyl_intensity: VinylIntensity::default(),
            tube: TubeSettings::default(),
            eq: Eq10Config::default(),
            volume: 1.0,
        }
    }
}

pub struct DspChain {
    settings: DspSettings,
    hf_restore: HfRestoreDsp,
    vinyl: VinylDsp,
    tube: NamTubeStage,
    eq: Equalizer10,
}

impl DspChain {
    pub fn new(sample_rate: u32) -> Self {
        Self {
            settings: DspSettings::default(),
            hf_restore: HfRestoreDsp::new(sample_rate),
            vinyl: VinylDsp::new(sample_rate),
            tube: NamTubeStage::new(sample_rate),
            eq: Equalizer10::new(sample_rate),
        }
    }

    pub fn configure(&mut self, sample_rate: u32) {
        self.hf_restore.configure(sample_rate);
        self.vinyl.configure(sample_rate);
        self.tube.configure(sample_rate);
        self.eq.configure(sample_rate);
    }

    pub fn reset(&mut self) {
        self.hf_restore.reset();
        self.vinyl.reset();
        self.tube.reset();
        self.eq.reset();
    }

    pub fn set_source_is_lossy(&mut self, is_lossy: bool) {
        self.hf_restore.set_source_is_lossy(is_lossy);
    }

    pub fn hf_restore_active(&self) -> bool {
        !self.settings.direct_source && self.hf_restore.is_active()
    }

    pub fn install_tube_bank(&mut self, bank: Option<PreparedNamTube>) {
        self.tube.install_bank(bank);
    }

    pub fn take_tube_bank(&mut self) -> Option<PreparedNamTube> {
        self.tube.take_bank()
    }

    pub fn tube_active_label(&self) -> Option<String> {
        if self.settings.direct_source {
            return None;
        }
        self.tube.active_label()
    }

    pub fn tube_model_info(&self) -> Option<&NamModelInfo> {
        self.tube.model_info()
    }

    pub fn apply_settings(&mut self, s: DspSettings) {
        self.settings = s;
        let mut hf_cfg = s.hf_restore;
        if s.direct_source {
            hf_cfg.enabled = false;
        }
        self.hf_restore.set_config(hf_cfg);
        self.vinyl.set_enabled(!s.direct_source && s.vinyl_enabled);
        self.vinyl.set_mode(s.vinyl_mode);
        self.vinyl.set_intensity(s.vinyl_intensity);
        let mut tube_cfg = s.tube;
        if s.direct_source {
            tube_cfg.enabled = false;
        }
        self.tube.set_settings(tube_cfg);
        let mut eq_cfg = s.eq;
        if s.direct_source {
            eq_cfg.enabled = false;
        }
        self.eq.set_config(eq_cfg);
    }

    pub fn settings(&self) -> DspSettings {
        self.settings
    }

    /// Processes stereo interleaved f32 samples in place and returns `(peak_l, peak_r)` in [0.0, 1.0].
    /// Intermediate DSP stages run unclipped in floating point; final clamping happens once after volume.
    pub fn process_f32(&mut self, pcm: &mut [f32]) -> (f32, f32) {
        if !self.settings.direct_source {
            self.hf_restore.process_f32(pcm);
            self.vinyl.process_f32(pcm);
            self.tube.process_f32(pcm);
            self.eq.process_f32(pcm);
            let vol = self.settings.volume.clamp(0.0, 1.0);
            if (vol - 1.0).abs() > 1e-5 {
                for s in pcm.iter_mut() {
                    *s *= vol;
                }
            }
            for s in pcm.iter_mut() {
                *s = s.clamp(-1.0, 1.0);
            }
        }
        let mut peak_l = 0.0_f32;
        let mut peak_r = 0.0_f32;
        let (frames_slice, _) = pcm.as_chunks::<2>();
        for frame in frames_slice {
            let l = frame[0].abs();
            let r = frame[1].abs();
            if l > peak_l {
                peak_l = l;
            }
            if r > peak_r {
                peak_r = r;
            }
        }
        (peak_l.min(1.0), peak_r.min(1.0))
    }

    /// Drain buffered tail frames from stateful stages (such as NAM Tube's high-sample-rate
    /// `RateBridge`) at EOF, applying downstream EQ/volume/clamping to the drained tail.
    pub fn flush_tail(&mut self, out: &mut Vec<f32>) {
        if self.settings.direct_source {
            return;
        }
        let start = out.len();
        self.tube.flush(out);
        if out.len() > start {
            let tail = &mut out[start..];
            self.eq.process_f32(tail);
            let vol = self.settings.volume.clamp(0.0, 1.0);
            if (vol - 1.0).abs() > 1e-5 {
                for s in tail.iter_mut() {
                    *s *= vol;
                }
            }
            for s in tail.iter_mut() {
                *s = s.clamp(-1.0, 1.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dsp_settings_deserializes_without_hf_restore_field() {
        let legacy_json = r#"{
            "direct_source": false,
            "vinyl_enabled": true,
            "vinyl_mode": "Standard",
            "eq": { "enabled": false, "gains_db": [0,0,0,0,0,0,0,0,0,0], "auto_preamp": true },
            "volume": 0.9
        }"#;
        let parsed: DspSettings = serde_json::from_str(legacy_json).unwrap();
        assert!(!parsed.hf_restore.enabled);
        assert!(parsed.hf_restore.auto_lossy_only);
        assert!(!parsed.hf_restore.upsample_2x);
        assert_eq!(parsed.vinyl_intensity, VinylIntensity::Warm);
    }

    #[test]
    fn dsp_chain_respects_direct_source_and_lossy_flag() {
        let mut chain = DspChain::new(48_000);
        let mut s = DspSettings::default();
        s.hf_restore.enabled = true;
        s.hf_restore.auto_lossy_only = true;
        chain.apply_settings(s);

        chain.set_source_is_lossy(false);
        assert!(!chain.hf_restore_active());

        chain.set_source_is_lossy(true);
        assert!(chain.hf_restore_active());

        s.direct_source = true;
        chain.apply_settings(s);
        assert!(!chain.hf_restore_active());
    }
}
