pub mod dither;
pub mod dsd_to_pcm;
pub mod eq10;
pub mod vinyl;

use eq10::{Eq10Config, Equalizer10};
use serde::{Deserialize, Serialize};
use vinyl::{VinylDsp, VinylIntensity, VinylMode};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DspSettings {
    pub direct_source: bool,
    pub vinyl_enabled: bool,
    pub vinyl_mode: VinylMode,
    #[serde(default)]
    pub vinyl_intensity: VinylIntensity,
    pub eq: Eq10Config,
    /// Software volume in linear [0.0, 1.0], ignored in bit-perfect Direct Source / DoP mode.
    pub volume: f32,
}

impl Default for DspSettings {
    fn default() -> Self {
        Self {
            direct_source: false,
            vinyl_enabled: false,
            vinyl_mode: VinylMode::Standard,
            vinyl_intensity: VinylIntensity::default(),
            eq: Eq10Config::default(),
            volume: 1.0,
        }
    }
}

pub struct DspChain {
    settings: DspSettings,
    vinyl: VinylDsp,
    eq: Equalizer10,
}

impl DspChain {
    pub fn new(sample_rate: u32) -> Self {
        Self {
            settings: DspSettings::default(),
            vinyl: VinylDsp::new(sample_rate),
            eq: Equalizer10::new(sample_rate),
        }
    }

    pub fn configure(&mut self, sample_rate: u32) {
        self.vinyl.configure(sample_rate);
        self.eq.configure(sample_rate);
    }

    pub fn reset(&mut self) {
        self.vinyl.reset();
        self.eq.reset();
    }

    pub fn apply_settings(&mut self, s: DspSettings) {
        self.settings = s;
        self.vinyl.set_enabled(!s.direct_source && s.vinyl_enabled);
        self.vinyl.set_mode(s.vinyl_mode);
        self.vinyl.set_intensity(s.vinyl_intensity);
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
            self.vinyl.process_f32(pcm);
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
        for frame in pcm.chunks_exact(2) {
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
}
