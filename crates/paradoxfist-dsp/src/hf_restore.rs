//! Pure-Rust adaptive high-frequency restoration / harmonic exciter engine (44.1 kHz – 384 kHz).
//!
//! Designed as a clean, zero-dependency, `f64` TDF-II DSP stage for lossy compressed sources
//! (MP3, AAC, OGG Vorbis, Opus, etc.) while keeping lossless / Hi-Res / DSD tracks untouched
//! when `auto_lossy_only` is enabled.
//!
//! Signal path (zero heap allocation in the audio hot path):
//!   1. Adaptive brickwall cutoff estimator (4-band `f64` energy ratio trackers)
//!   2. Upper-mid driver band extraction (`f64` 4th-order Butterworth HPF + LPF)
//!   3. Asymmetric even/odd soft-saturation harmonic generator + envelope follower
//!   4. Adaptive high-pass blend + gentle ultrasonic / sibilance roll-off LPF
//!   5. Subtle micro-transient air lift with smooth soft-knee safety limiting

use serde::{Deserialize, Serialize};
use std::f64::consts::{FRAC_1_SQRT_2, PI};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum HfRestoreStrength {
    /// Gentle air recovery suited for high-bitrate lossy files (256–320 kbps).
    Subtle,
    /// Balanced harmonic extension & transient lift (160–256 kbps).
    #[default]
    Standard,
    /// Stronger upper-band reconstruction for heavily band-limited audio (<=128 kbps).
    Strong,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HfRestoreConfig {
    pub enabled: bool,
    pub strength: HfRestoreStrength,
    /// Automatically bypass lossless / Hi-Res / DSD sources so bit-perfect tracks stay untouched.
    pub auto_lossy_only: bool,
    /// Optionally upsample PCM 2x (e.g. 44.1/48 kHz -> 88.2/96 kHz) via FFT resampler before restoration.
    #[serde(default)]
    pub upsample_2x: bool,
}

impl Default for HfRestoreConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            strength: HfRestoreStrength::Standard,
            auto_lossy_only: true,
            upsample_2x: false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct StrengthParams {
    drive: f64,
    odd_mix: f64,
    even_mix: f64,
    wet_gain: f64,
    transient_amt: f64,
}

fn params_for(strength: HfRestoreStrength) -> StrengthParams {
    match strength {
        HfRestoreStrength::Subtle => StrengthParams {
            drive: 2.4,
            odd_mix: 0.65,
            even_mix: 0.35,
            wet_gain: 0.32,
            transient_amt: 0.16,
        },
        HfRestoreStrength::Standard => StrengthParams {
            drive: 3.4,
            odd_mix: 0.58,
            even_mix: 0.42,
            wet_gain: 0.52,
            transient_amt: 0.26,
        },
        HfRestoreStrength::Strong => StrengthParams {
            drive: 4.6,
            odd_mix: 0.50,
            even_mix: 0.50,
            wet_gain: 0.78,
            transient_amt: 0.38,
        },
    }
}

/// Double-precision Transposed Direct Form II stereo biquad filter.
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

    fn set_bypass(&mut self) {
        self.b0 = 1.0;
        self.b1 = 0.0;
        self.b2 = 0.0;
        self.a1 = 0.0;
        self.a2 = 0.0;
    }

    fn set_lpf2(&mut self, fs: u32, fc: f64, q: f64) {
        let nyq_lim = (fs as f64) * 0.47;
        if fc >= nyq_lim || fc <= 10.0 || q <= 0.0 {
            self.set_bypass();
            return;
        }
        let w0 = 2.0 * PI * fc / fs as f64;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        self.b0 = ((1.0 - cos_w0) * 0.5) / a0;
        self.b1 = (1.0 - cos_w0) / a0;
        self.b2 = self.b0;
        self.a1 = (-2.0 * cos_w0) / a0;
        self.a2 = (1.0 - alpha) / a0;
    }

    fn set_hpf2(&mut self, fs: u32, fc: f64, q: f64) {
        let nyq_lim = (fs as f64) * 0.47;
        if fc >= nyq_lim || fc <= 10.0 || q <= 0.0 {
            self.set_bypass();
            return;
        }
        let w0 = 2.0 * PI * fc / fs as f64;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        self.b0 = ((1.0 + cos_w0) * 0.5) / a0;
        self.b1 = -(1.0 + cos_w0) / a0;
        self.b2 = self.b0;
        self.a1 = (-2.0 * cos_w0) / a0;
        self.a2 = (1.0 - alpha) / a0;
    }

    fn set_bpf2(&mut self, fs: u32, fc: f64, q: f64) {
        let nyq_lim = (fs as f64) * 0.47;
        if fc >= nyq_lim || fc <= 10.0 || q <= 0.0 {
            self.b0 = 0.0;
            self.b1 = 0.0;
            self.b2 = 0.0;
            self.a1 = 0.0;
            self.a2 = 0.0;
            return;
        }
        let w0 = 2.0 * PI * fc / fs as f64;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        self.b0 = alpha / a0;
        self.b1 = 0.0;
        self.b2 = -alpha / a0;
        self.a1 = (-2.0 * cos_w0) / a0;
        self.a2 = (1.0 - alpha) / a0;
    }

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

    #[inline]
    fn step_mono(&mut self, x: f64) -> f64 {
        self.step_l(x)
    }
}

/// 4th-order Butterworth cascade for cleaner slope isolation.
#[derive(Debug, Clone)]
struct BiquadPair64 {
    s1: Biquad64,
    s2: Biquad64,
}

impl BiquadPair64 {
    fn new() -> Self {
        Self {
            s1: Biquad64::new(),
            s2: Biquad64::new(),
        }
    }

    fn reset(&mut self) {
        self.s1.reset();
        self.s2.reset();
    }

    fn set_hpf4(&mut self, fs: u32, fc: f64) {
        // 4th-order Butterworth Q sections
        self.s1.set_hpf2(fs, fc, 0.5411961);
        self.s2.set_hpf2(fs, fc, 1.3065630);
    }

    fn set_lpf4(&mut self, fs: u32, fc: f64) {
        self.s1.set_lpf2(fs, fc, 0.5411961);
        self.s2.set_lpf2(fs, fc, 1.3065630);
    }

    fn set_bpf4(&mut self, fs: u32, fc: f64, q: f64) {
        self.s1.set_bpf2(fs, fc, q);
        self.s2.set_bpf2(fs, fc, q);
    }

    #[inline]
    fn step_mono(&mut self, x: f64) -> f64 {
        self.s2.step_mono(self.s1.step_mono(x))
    }

    #[inline]
    fn step_l(&mut self, x: f64) -> f64 {
        self.s2.step_l(self.s1.step_l(x))
    }

    #[inline]
    fn step_r(&mut self, x: f64) -> f64 {
        self.s2.step_r(self.s1.step_r(x))
    }
}

/// Smooth soft-knee ceiling to prevent sharp harmonic spikes.
#[inline]
fn soft_limit(x: f64, knee: f64) -> f64 {
    if x.abs() <= knee {
        x
    } else {
        let sign = x.signum();
        let excess = x.abs() - knee;
        sign * (knee + (1.0 - knee) * (excess / (1.0 - knee)).tanh())
    }
}

/// Quantized cutoff bands used to avoid recalculating biquad coefficients continuously.
const CUTOFF_BANDS_HZ: [f64; 4] = [14_000.0, 15_500.0, 17_000.0, 18_500.0];

pub struct HfRestoreDsp {
    config: HfRestoreConfig,
    source_is_lossy: bool,
    sample_rate: u32,

    // Adaptive spectral cutoff estimator (mono sum L+R, cascaded 4th-order BPF for steep skirts)
    probe_ref: BiquadPair64, // ~6 kHz reference band
    probe_14k: BiquadPair64, // ~14 kHz
    probe_16k: BiquadPair64, // ~16 kHz
    probe_18k: BiquadPair64, // ~18 kHz
    env_ref: f64,
    env_14k: f64,
    env_16k: f64,
    env_18k: f64,
    probe_alpha: f64,
    estimated_cutoff_idx: usize,
    pending_cutoff_idx: usize,
    cutoff_hold_frames: u32,
    cutoff_hold_limit: u32,

    // Driver band extractor (upper-mid harmonics source: ~4.2 kHz – 9.8 kHz)
    drv_hpf: BiquadPair64,
    drv_lpf: BiquadPair64,

    // Reconstructed harmonic output shaping
    out_hpf: BiquadPair64,
    out_lpf: BiquadPair64,
    sibilance_lpf: Biquad64,

    // Envelope & micro-transient trackers
    drv_env_fast_l: f64,
    drv_env_fast_r: f64,
    drv_env_slow_l: f64,
    drv_env_slow_r: f64,
    env_fast_a: f64,
    env_slow_a: f64,

    // Gentle DC blocker on even-harmonic path
    dc_x_l: f64,
    dc_y_l: f64,
    dc_x_r: f64,
    dc_y_r: f64,
    dc_r: f64,

    // Smooth wet gain ramp to prevent clicks on live toggle / cutoff shifts
    wet_smooth: f64,
    wet_alpha: f64,
}

impl HfRestoreDsp {
    pub fn new(sample_rate: u32) -> Self {
        let mut s = Self {
            config: HfRestoreConfig::default(),
            source_is_lossy: false,
            sample_rate: sample_rate.max(8000),
            probe_ref: BiquadPair64::new(),
            probe_14k: BiquadPair64::new(),
            probe_16k: BiquadPair64::new(),
            probe_18k: BiquadPair64::new(),
            env_ref: 0.0,
            env_14k: 0.0,
            env_16k: 0.0,
            env_18k: 0.0,
            probe_alpha: 0.001,
            estimated_cutoff_idx: 2, // default 17 kHz
            pending_cutoff_idx: 2,
            cutoff_hold_frames: 0,
            cutoff_hold_limit: 4800,
            drv_hpf: BiquadPair64::new(),
            drv_lpf: BiquadPair64::new(),
            out_hpf: BiquadPair64::new(),
            out_lpf: BiquadPair64::new(),
            sibilance_lpf: Biquad64::new(),
            drv_env_fast_l: 0.0,
            drv_env_fast_r: 0.0,
            drv_env_slow_l: 0.0,
            drv_env_slow_r: 0.0,
            env_fast_a: 0.01,
            env_slow_a: 0.0005,
            dc_x_l: 0.0,
            dc_y_l: 0.0,
            dc_x_r: 0.0,
            dc_y_r: 0.0,
            dc_r: 0.995,
            wet_smooth: 0.0,
            wet_alpha: 0.005,
        };
        s.configure(sample_rate);
        s
    }

    pub fn configure(&mut self, sample_rate: u32) {
        let fs = sample_rate.max(8000);
        self.sample_rate = fs;
        let fs_f = fs as f64;

        // Probe filters for adaptive brickwall cutoff detection (steep 4th-order BPF)
        self.probe_ref.set_bpf4(fs, 6_000.0_f64.min(fs_f * 0.40), 1.8);
        self.probe_14k.set_bpf4(fs, 14_000.0, 4.5);
        self.probe_16k.set_bpf4(fs, 16_000.0, 5.0);
        self.probe_18k.set_bpf4(fs, 18_000.0, 5.5);

        self.probe_alpha = 1.0 - (-1.0 / (fs_f * 0.08)).exp(); // ~80 ms smoothing
        self.cutoff_hold_limit = (fs_f * 0.25) as u32; // ~250 ms hysteresis

        // Driver band: upper-mid content generates natural musical harmonics into HF/UHF
        let drv_lo = 4_200.0_f64.min(fs_f * 0.22);
        let drv_hi = 9_600.0_f64.min(fs_f * 0.40);
        self.drv_hpf.set_hpf4(fs, drv_lo);
        self.drv_lpf.set_lpf4(fs, drv_hi);

        // Output ultrasonic / anti-alias roll-off
        // At 44.1/48 kHz, roll off gently below Nyquist to avoid aliasing foldback.
        // At 88.2 kHz+, allow smooth natural air extension up to ~28 kHz.
        let air_top = if fs >= 88_200 {
            28_000.0_f64.min(fs_f * 0.43)
        } else {
            fs_f * 0.44
        };
        self.out_lpf.set_lpf4(fs, air_top);
        let sib_fc = if fs >= 88_200 { 22_000.0 } else { fs_f * 0.42 };
        self.sibilance_lpf.set_lpf2(fs, sib_fc, FRAC_1_SQRT_2);

        self.env_fast_a = 1.0 - (-1.0 / (fs_f * 0.004)).exp(); // 4 ms
        self.env_slow_a = 1.0 - (-1.0 / (fs_f * 0.065)).exp(); // 65 ms
        self.dc_r = (-2.0 * PI * 30.0 / fs_f).exp();
        self.wet_alpha = 1.0 - (-1.0 / (fs_f * 0.015)).exp(); // 15 ms click-free ramp

        self.update_output_hpf(self.estimated_cutoff_idx);
        self.reset();
    }

    fn update_output_hpf(&mut self, idx: usize) {
        let clamped_idx = idx.min(CUTOFF_BANDS_HZ.len() - 1);
        let fs_f = self.sample_rate as f64;
        // Blend strictly below Nyquist with safe margin so 44.1/48 kHz remain stable.
        let target_fc = CUTOFF_BANDS_HZ[clamped_idx].min(fs_f * 0.40);
        // Scale down HPF center so reconstructed harmonics start smoothly near the cut knee.
        let blend_fc = (target_fc * 0.72).clamp(3_500.0, fs_f * 0.39);
        self.out_hpf.set_hpf4(self.sample_rate, blend_fc);
    }

    pub fn reset(&mut self) {
        self.probe_ref.reset();
        self.probe_14k.reset();
        self.probe_16k.reset();
        self.probe_18k.reset();
        self.env_ref = 0.0;
        self.env_14k = 0.0;
        self.env_16k = 0.0;
        self.env_18k = 0.0;
        self.estimated_cutoff_idx = 2;
        self.pending_cutoff_idx = 2;
        self.cutoff_hold_frames = 0;
        self.update_output_hpf(2);

        self.drv_hpf.reset();
        self.drv_lpf.reset();
        self.out_hpf.reset();
        self.out_lpf.reset();
        self.sibilance_lpf.reset();

        self.drv_env_fast_l = 0.0;
        self.drv_env_fast_r = 0.0;
        self.drv_env_slow_l = 0.0;
        self.drv_env_slow_r = 0.0;

        self.dc_x_l = 0.0;
        self.dc_y_l = 0.0;
        self.dc_x_r = 0.0;
        self.dc_y_r = 0.0;
        self.wet_smooth = if self.is_active() { 1.0 } else { 0.0 };
    }

    pub fn set_config(&mut self, config: HfRestoreConfig) {
        self.config = config;
    }

    pub fn config(&self) -> HfRestoreConfig {
        self.config
    }

    pub fn set_source_is_lossy(&mut self, is_lossy: bool) {
        self.source_is_lossy = is_lossy;
    }

    pub fn source_is_lossy(&self) -> bool {
        self.source_is_lossy
    }

    /// Returns `true` when restoration is actively processing audio.
    pub fn is_active(&self) -> bool {
        self.config.enabled && (!self.config.auto_lossy_only || self.source_is_lossy)
    }

    /// Current estimated brickwall cutoff frequency (Hz) for diagnostics / tests.
    pub fn estimated_cutoff_hz(&self) -> f64 {
        CUTOFF_BANDS_HZ[self.estimated_cutoff_idx.min(CUTOFF_BANDS_HZ.len() - 1)]
    }

    #[inline]
    fn estimate_cutoff_step(&mut self, mono: f64) {
        // Skip ultrasonic estimation if Nyquist is too low to inspect 14 kHz+
        if self.sample_rate < 32_000 {
            return;
        }
        let e_ref = self.probe_ref.step_mono(mono).abs();
        let e_14 = self.probe_14k.step_mono(mono).abs();
        let e_16 = self.probe_16k.step_mono(mono).abs();
        let e_18 = self.probe_18k.step_mono(mono).abs();

        let a = self.probe_alpha;
        self.env_ref += a * (e_ref - self.env_ref);
        self.env_14k += a * (e_14 - self.env_14k);
        self.env_16k += a * (e_16 - self.env_16k);
        self.env_18k += a * (e_18 - self.env_18k);

        // Only update decision when there is meaningful upper-mid content
        if self.env_ref < 1e-4 {
            return;
        }
        let r14 = self.env_14k / self.env_ref;
        let r16 = self.env_16k / self.env_ref;
        let r18 = self.env_18k / self.env_ref;

        let candidate = if r14 < 0.06 {
            0 // ~14 kHz (low bitrate / aggressive LPF)
        } else if r16 < 0.06 {
            1 // ~15.5 kHz (~128 kbps MP3)
        } else if r18 < 0.06 {
            2 // ~17 kHz (~160-192 kbps MP3/AAC)
        } else {
            3 // ~18.5 kHz+ (320 kbps / wideband)
        };

        if candidate == self.pending_cutoff_idx {
            if self.cutoff_hold_frames < self.cutoff_hold_limit {
                self.cutoff_hold_frames += 1;
            } else if candidate != self.estimated_cutoff_idx {
                self.estimated_cutoff_idx = candidate;
                self.update_output_hpf(candidate);
            }
        } else {
            self.pending_cutoff_idx = candidate;
            self.cutoff_hold_frames = 0;
        }
    }

    #[inline]
    fn generate_harmonics(x: f64, p: &StrengthParams) -> f64 {
        // Odd harmonics from soft tanh saturation minus linear fundamental
        let driven = x * p.drive;
        let odd = driven.tanh() - driven.clamp(-1.0, 1.0) * 0.55;
        // Even harmonics via asymmetric full-wave shaping (DC removed downstream)
        let even = x * x.abs() * (p.drive * 0.9);
        p.odd_mix * odd + p.even_mix * even
    }

    /// Process interleaved stereo `f32` PCM in place without intermediate hard clipping.
    pub fn process_f32(&mut self, pcm: &mut [f32]) {
        if pcm.len() < 2 {
            return;
        }
        let target_wet = if self.is_active() { 1.0 } else { 0.0 };
        if target_wet == 0.0 && self.wet_smooth < 1e-5 {
            self.wet_smooth = 0.0;
            return;
        }

        let p = params_for(self.config.strength);
        let cutoff_idx = self.estimated_cutoff_idx;
        // Gently reduce added air if the track already has strong high-frequency energy (~18.5 kHz+)
        let adaptive_scale = match cutoff_idx {
            0 => 1.15,
            1 => 1.05,
            2 => 0.92,
            _ => 0.65,
        };
        let wet_gain_base = p.wet_gain * adaptive_scale;

        let (frames_slice, _) = pcm.as_chunks_mut::<2>();
        for frame in frames_slice {
            let dry_l = frame[0] as f64;
            let dry_r = frame[1] as f64;

            self.wet_smooth += self.wet_alpha * (target_wet - self.wet_smooth);

            // Track adaptive brickwall cutoff from mono sum
            self.estimate_cutoff_step(0.5 * (dry_l + dry_r));

            // 1. Extract clean upper-mid driver band
            let drv_l = self.drv_lpf.step_l(self.drv_hpf.step_l(dry_l));
            let drv_r = self.drv_lpf.step_r(self.drv_hpf.step_r(dry_r));

            // 2. Fast & slow envelope trackers for transient lift and quiet-passage gating
            let abs_l = drv_l.abs();
            let abs_r = drv_r.abs();
            self.drv_env_fast_l += self.env_fast_a * (abs_l - self.drv_env_fast_l);
            self.drv_env_fast_r += self.env_fast_a * (abs_r - self.drv_env_fast_r);
            self.drv_env_slow_l += self.env_slow_a * (abs_l - self.drv_env_slow_l);
            self.drv_env_slow_r += self.env_slow_a * (abs_r - self.drv_env_slow_r);

            let trans_l = ((self.drv_env_fast_l - self.drv_env_slow_l).max(0.0)
                / (self.drv_env_slow_l + 1e-4))
                .min(2.0);
            let trans_r = ((self.drv_env_fast_r - self.drv_env_slow_r).max(0.0)
                / (self.drv_env_slow_r + 1e-4))
                .min(2.0);

            // 3. Generate even/odd musical harmonics & remove DC
            let raw_l = Self::generate_harmonics(drv_l, &p);
            let raw_r = Self::generate_harmonics(drv_r, &p);

            let dc_out_l = raw_l - self.dc_x_l + self.dc_r * self.dc_y_l;
            self.dc_x_l = raw_l;
            self.dc_y_l = dc_out_l;

            let dc_out_r = raw_r - self.dc_x_r + self.dc_r * self.dc_y_r;
            self.dc_x_r = raw_r;
            self.dc_y_r = dc_out_r;

            // 4. Modulate gently with driver envelope (eliminates noise-floor hiss)
            let gate_l = (self.drv_env_fast_l / (self.drv_env_fast_l + 0.008)).min(1.0);
            let gate_r = (self.drv_env_fast_r / (self.drv_env_fast_r + 0.008)).min(1.0);

            let mod_l = dc_out_l * gate_l * (1.0 + p.transient_amt * trans_l);
            let mod_r = dc_out_r * gate_r * (1.0 + p.transient_amt * trans_r);

            // 5. High-pass isolate reconstructed missing band + smooth ultrasonic roll-off
            let hp_l = self.out_hpf.step_l(mod_l);
            let hp_r = self.out_hpf.step_r(mod_r);
            let air_l = self.sibilance_lpf.step_l(self.out_lpf.step_l(hp_l));
            let air_r = self.sibilance_lpf.step_r(self.out_lpf.step_r(hp_r));

            let wet_l = soft_limit(air_l * wet_gain_base, 0.28) * self.wet_smooth;
            let wet_r = soft_limit(air_r * wet_gain_base, 0.28) * self.wet_smooth;

            frame[0] = (dry_l + wet_l) as f32;
            frame[1] = (dry_r + wet_r) as f32;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn high_band_rms(buf: &[f32], fs: u32, fc: f64) -> f64 {
        let mut hpf = BiquadPair64::new();
        hpf.set_hpf4(fs, fc);
        let skip = (buf.len() / 2) / 3;
        let mut sum2 = 0.0_f64;
        let mut count = 0usize;
        let (frames_slice, _) = buf.as_chunks::<2>();
        for (i, frame) in frames_slice.iter().enumerate() {
            let y = hpf.step_l(frame[0] as f64);
            if i >= skip {
                sum2 += y * y;
                count += 1;
            }
        }
        if count == 0 {
            0.0
        } else {
            (sum2 / count as f64).sqrt()
        }
    }

    #[test]
    fn bypass_when_disabled_or_lossless_auto() {
        let mut dsp = HfRestoreDsp::new(48000);
        let orig = vec![0.1_f32, -0.2, 0.35, -0.45, 0.2, -0.1];

        // Disabled -> exact bypass
        let mut buf = orig.clone();
        dsp.set_source_is_lossy(true);
        dsp.process_f32(&mut buf);
        assert_eq!(buf, orig);

        // Enabled + auto_lossy_only + lossless source -> exact bypass
        dsp.set_config(HfRestoreConfig {
            enabled: true,
            strength: HfRestoreStrength::Strong,
            auto_lossy_only: true,
            upsample_2x: false,
        });
        dsp.set_source_is_lossy(false);
        dsp.reset();
        let mut buf2 = orig.clone();
        dsp.process_f32(&mut buf2);
        assert_eq!(buf2, orig);
        assert!(!dsp.is_active());
    }

    #[test]
    fn restores_high_frequency_energy_on_bandlimited_lossy_signal() {
        let fs = 96_000_u32;
        let frames = 24_000usize;
        let mut src = vec![0.0_f32; frames * 2];
        // Multi-tone upper-mid content strictly below 10 kHz (simulating band-limited lossy track)
        for i in 0..frames {
            let t = i as f64 / fs as f64;
            let s = (0.28 * (2.0 * PI * 5_200.0 * t).sin()
                + 0.22 * (2.0 * PI * 7_100.0 * t).sin()
                + 0.16 * (2.0 * PI * 8_900.0 * t).sin()) as f32;
            src[i * 2] = s;
            src[i * 2 + 1] = s;
        }

        let mut subtle = src.clone();
        let mut strong = src.clone();

        let mut dsp_subtle = HfRestoreDsp::new(fs);
        dsp_subtle.set_source_is_lossy(true);
        dsp_subtle.set_config(HfRestoreConfig {
            enabled: true,
            strength: HfRestoreStrength::Subtle,
            auto_lossy_only: true,
            upsample_2x: false,
        });
        dsp_subtle.reset();
        dsp_subtle.process_f32(&mut subtle);

        let mut dsp_strong = HfRestoreDsp::new(fs);
        dsp_strong.set_source_is_lossy(true);
        dsp_strong.set_config(HfRestoreConfig {
            enabled: true,
            strength: HfRestoreStrength::Strong,
            auto_lossy_only: true,
            upsample_2x: false,
        });
        dsp_strong.reset();
        dsp_strong.process_f32(&mut strong);

        // Measure newly synthesized high-frequency harmonic energy (processed - dry) above 14 kHz
        // so lower-band leakage through the measurement HPF does not mask subtle harmonic phase.
        let diff_buf = |a: &[f32], b: &[f32]| -> Vec<f32> {
            a.iter().zip(b.iter()).map(|(x, y)| x - y).collect()
        };
        let dry_hf = high_band_rms(&src, fs, 16_000.0);
        let subtle_added = high_band_rms(&diff_buf(&subtle, &src), fs, 14_000.0);
        let strong_added = high_band_rms(&diff_buf(&strong, &src), fs, 14_000.0);
        let strong_total = high_band_rms(&strong, fs, 16_000.0);

        assert!(
            subtle_added > 1e-3,
            "subtle should synthesize HF harmonics (subtle_added={}, strong_added={})",
            subtle_added,
            strong_added
        );
        assert!(
            strong_added > subtle_added * 1.5,
            "strong ({}) should restore more HF than subtle ({})",
            strong_added,
            subtle_added
        );
        assert!(
            strong_total > dry_hf + 1e-3,
            "strong total HF ({}) should exceed dry leakage ({})",
            strong_total,
            dry_hf
        );
        assert!(strong.iter().all(|v| v.is_finite() && v.abs() < 1.5));
    }

    #[test]
    fn stable_across_all_supported_sample_rates() {
        for &fs in &[44_100u32, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000] {
            let mut dsp = HfRestoreDsp::new(fs);
            dsp.set_source_is_lossy(true);
            dsp.set_config(HfRestoreConfig {
                enabled: true,
                strength: HfRestoreStrength::Standard,
                auto_lossy_only: false,
                upsample_2x: false,
            });
            dsp.reset();
            let frames = 8_000usize;
            let mut buf = vec![0.0_f32; frames * 2];
            for i in 0..frames {
                let t = i as f64 / fs as f64;
                let s = (0.3 * (2.0 * PI * 6_000.0 * t).sin()) as f32;
                buf[i * 2] = s;
                buf[i * 2 + 1] = -s;
            }
            dsp.process_f32(&mut buf);
            assert!(
                buf.iter().all(|v| v.is_finite() && v.abs() < 1.5),
                "unstable output at {} Hz",
                fs
            );
        }
    }

    #[test]
    fn cutoff_estimator_detects_low_vs_wide_bandwidth() {
        let fs = 48_000u32;
        let frames = 40_000usize;

        let mut dsp_low = HfRestoreDsp::new(fs);
        let mut buf_low = vec![0.0_f32; frames * 2];
        for i in 0..frames {
            let t = i as f64 / fs as f64;
            let s = (0.35 * (2.0 * PI * 6_000.0 * t).sin()) as f32;
            buf_low[i * 2] = s;
            buf_low[i * 2 + 1] = s;
        }
        dsp_low.set_source_is_lossy(true);
        dsp_low.set_config(HfRestoreConfig {
            enabled: true,
            strength: HfRestoreStrength::Standard,
            auto_lossy_only: true,
            upsample_2x: false,
        });
        dsp_low.reset();
        dsp_low.process_f32(&mut buf_low);
        assert!(
            dsp_low.estimated_cutoff_hz() <= 15_500.0,
            "expected low cutoff <= 15500, got {}",
            dsp_low.estimated_cutoff_hz()
        );

        let mut dsp_wide = HfRestoreDsp::new(fs);
        let mut buf_wide = vec![0.0_f32; frames * 2];
        for i in 0..frames {
            let t = i as f64 / fs as f64;
            let s = (0.25 * (2.0 * PI * 6_000.0 * t).sin()
                + 0.25 * (2.0 * PI * 14_000.0 * t).sin()
                + 0.25 * (2.0 * PI * 16_000.0 * t).sin()
                + 0.25 * (2.0 * PI * 18_000.0 * t).sin()) as f32;
            buf_wide[i * 2] = s;
            buf_wide[i * 2 + 1] = s;
        }
        dsp_wide.set_source_is_lossy(true);
        dsp_wide.set_config(HfRestoreConfig {
            enabled: true,
            strength: HfRestoreStrength::Standard,
            auto_lossy_only: true,
            upsample_2x: false,
        });
        dsp_wide.reset();
        dsp_wide.process_f32(&mut buf_wide);
        assert!(
            dsp_wide.estimated_cutoff_hz() >= 18_000.0,
            "expected wide cutoff >= 18000, got {}",
            dsp_wide.estimated_cutoff_hz()
        );
    }
}
