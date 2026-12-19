//! True 10-band Walkman graphic equalizer (31 Hz .. 16 kHz, +/-10 dB in 0.5 dB steps),
//! implemented with f64 internal RBJ peaking biquads for audiophile precision.

use serde::{Deserialize, Serialize};
use std::f64::consts::PI;

pub const BAND_FREQS_HZ: [f64; 10] = [
    31.0, 62.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Eq10Config {
    pub enabled: bool,
    /// Gain in dB for each of the 10 bands, clamped to [-10.0, +10.0].
    pub gains_db: [f32; 10],
    /// Preamp headroom in dB (automatically prevents clipping when boosting).
    pub auto_preamp: bool,
}

impl Default for Eq10Config {
    fn default() -> Self {
        Self {
            enabled: false,
            gains_db: [0.0; 10],
            auto_preamp: true,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct Biquad64 {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1_l: f64,
    z2_l: f64,
    z1_r: f64,
    z2_r: f64,
}

impl Biquad64 {
    fn new() -> Self {
        Self {
            b0: 1.0,
            ..Default::default()
        }
    }

    fn reset(&mut self) {
        self.z1_l = 0.0;
        self.z2_l = 0.0;
        self.z1_r = 0.0;
        self.z2_r = 0.0;
    }

    fn set_peaking(&mut self, fs: u32, fc: f64, gain_db: f64, q: f64) {
        if gain_db.abs() < 0.01 || fc >= (fs as f64) * 0.49 || q <= 0.0 {
            self.b0 = 1.0;
            self.b1 = 0.0;
            self.b2 = 0.0;
            self.a1 = 0.0;
            self.a2 = 0.0;
            return;
        }
        let w0 = 2.0 * PI * fc / fs as f64;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let a = 10.0_f64.powf(gain_db / 40.0);
        let a0 = 1.0 + alpha / a;
        self.b0 = (1.0 + alpha * a) / a0;
        self.b1 = (-2.0 * cos_w0) / a0;
        self.b2 = (1.0 - alpha * a) / a0;
        self.a1 = (-2.0 * cos_w0) / a0;
        self.a2 = (1.0 - alpha / a) / a0;
    }

    fn magnitude_at(&self, w0: f64) -> f64 {
        let cos_w = w0.cos();
        let sin_w = w0.sin();
        let cos_2w = (2.0 * w0).cos();
        let sin_2w = (2.0 * w0).sin();
        let num_re = self.b0 + self.b1 * cos_w + self.b2 * cos_2w;
        let num_im = -(self.b1 * sin_w + self.b2 * sin_2w);
        let den_re = 1.0 + self.a1 * cos_w + self.a2 * cos_2w;
        let den_im = -(self.a1 * sin_w + self.a2 * sin_2w);
        let num_mag2 = num_re * num_re + num_im * num_im;
        let den_mag2 = (den_re * den_re + den_im * den_im).max(1e-24);
        (num_mag2 / den_mag2).sqrt()
    }

    /// Transposed Direct Form II (excellent numerical stability in f64).
    #[inline]
    fn step_l(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1_l;
        self.z1_l = self.b1 * x - self.a1 * y + self.z2_l;
        self.z2_l = self.b2 * x - self.a2 * y;
        y
    }

    #[inline]
    fn step_r(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1_r;
        self.z1_r = self.b1 * x - self.a1 * y + self.z2_r;
        self.z2_r = self.b2 * x - self.a2 * y;
        y
    }
}

pub struct Equalizer10 {
    config: Eq10Config,
    sample_rate: u32,
    preamp_lin: f64,
    bands: [Biquad64; 10],
}

impl Equalizer10 {
    pub fn new(sample_rate: u32) -> Self {
        let mut eq = Self {
            config: Eq10Config::default(),
            sample_rate: sample_rate.max(8000),
            preamp_lin: 1.0,
            bands: std::array::from_fn(|_| Biquad64::new()),
        };
        eq.recompute_coeffs();
        eq
    }

    pub fn configure(&mut self, sample_rate: u32) {
        self.sample_rate = sample_rate.max(8000);
        self.recompute_coeffs();
        self.reset();
    }

    pub fn reset(&mut self) {
        for b in &mut self.bands {
            b.reset();
        }
    }

    pub fn set_config(&mut self, mut config: Eq10Config) {
        for g in &mut config.gains_db {
            *g = g.clamp(-10.0, 10.0);
        }
        self.config = config;
        self.recompute_coeffs();
    }

    pub fn config(&self) -> Eq10Config {
        self.config
    }

    fn recompute_coeffs(&mut self) {
        // Octave spacing -> Q = 1.414 gives smooth classic Walkman graphic EQ overlap
        let q = 1.414;
        for (i, &fc) in BAND_FREQS_HZ.iter().enumerate() {
            let g = self.config.gains_db[i] as f64;
            self.bands[i].set_peaking(self.sample_rate, fc, g, q);
        }
        // Compute true combined cascaded peak gain across 20 Hz..Nyquist so adjacent
        // overlapping boosts (e.g. Heavy/Pop/Vocal presets) never clip downstream.
        if self.config.auto_preamp {
            let nyquist = (self.sample_rate as f64 * 0.49).max(200.0);
            let f_min = 20.0_f64;
            let steps = 160usize;
            let mut max_gain = 1.0_f64;
            for s in 0..=steps {
                let frac = s as f64 / steps as f64;
                let freq = f_min * (nyquist / f_min).powf(frac);
                let w0 = 2.0 * PI * freq / self.sample_rate as f64;
                let mut total_mag = 1.0_f64;
                for band in &self.bands {
                    total_mag *= band.magnitude_at(w0);
                }
                if total_mag > max_gain {
                    max_gain = total_mag;
                }
            }
            self.preamp_lin = 1.0 / max_gain;
        } else {
            self.preamp_lin = 1.0;
        }
    }

    pub fn process_f32(&mut self, pcm: &mut [f32]) {
        if !self.config.enabled || pcm.len() < 2 {
            return;
        }
        for frame in pcm.chunks_exact_mut(2) {
            let mut l = frame[0] as f64 * self.preamp_lin;
            let mut r = frame[1] as f64 * self.preamp_lin;
            for band in &mut self.bands {
                l = band.step_l(l);
                r = band.step_r(r);
            }
            frame[0] = l as f32;
            frame[1] = r as f32;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_eq_is_transparent() {
        let mut eq = Equalizer10::new(96000);
        eq.set_config(Eq10Config {
            enabled: true,
            gains_db: [0.0; 10],
            auto_preamp: true,
        });
        let orig = vec![0.4_f32, -0.6, 0.25, -0.8, 0.1, 0.9];
        let mut buf = orig.clone();
        eq.process_f32(&mut buf);
        for (a, b) in buf.iter().zip(orig.iter()) {
            assert!((a - b).abs() < 1e-6);
        }
    }

    #[test]
    fn band_boost_increases_target_frequency() {
        let fs = 48000;
        let mut eq = Equalizer10::new(fs);
        let mut gains = [0.0_f32; 10];
        gains[5] = 6.0; // 1000 Hz +6 dB
        eq.set_config(Eq10Config {
            enabled: true,
            gains_db: gains,
            auto_preamp: false,
        });
        let mut buf = vec![0.0_f32; 4096];
        for i in 0..2048 {
            let s = (2.0 * PI * 1000.0 * i as f64 / fs as f64).sin() as f32 * 0.2;
            buf[i * 2] = s;
            buf[i * 2 + 1] = s;
        }
        eq.process_f32(&mut buf);
        // Measure steady-state peak in second half: should be ~2x (0.4, +6 dB)
        let peak = buf[2048..].iter().map(|v| v.abs()).fold(0.0_f32, f32::max);
        assert!((peak - 0.4).abs() < 0.02, "expected ~0.4 peak, got {}", peak);
    }
}
