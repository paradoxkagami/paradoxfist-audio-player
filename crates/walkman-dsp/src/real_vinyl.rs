//! Pure-Rust implementation of Sony NW-WM1A/WM1Z Vinyl Processor (REALVINYL DSP),
//! reverse-engineered from libSoundServiceFw.so (EffectInit/Update/ExecuteRealVinyl,
//! CalcCoef, Stylus Scratch ROM table @ 0x2a4994) and vinylcoeff.csv (presets 1..4).
//!
//! All four active sound-shaping modules (zero heap allocation in hot path):
//!   1. Turntable acoustic feedback (`vinyl_vib`): -31.5 dB -> 7-stage cascaded RBJ IIR (f64 TDF-II) -> 12 ms delay
//!   2. Tonearm resonance (`arm_resonance`): 10.5 Hz (-54 dB) & 12.5 Hz (-60 dB) anti-phase sines
//!   3. Stylus scratch (`stylus_scratch`): 0.70 Hz periodic ROM wf9 impulse (2x interpolated at 352.8/384 kHz)
//!   4. Surface noise (`surface_noise`): dual-LFSR (x^31+x^3+1, x^29+x^2+1) ternary noise -> 3-stage f64 IIR

use serde::{Deserialize, Serialize};
use std::f64::consts::{FRAC_1_SQRT_2, PI};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum VinylMode {
    Standard = 1,
    ArmResonance = 2,
    TurntableResonance = 3,
    SurfaceNoise = 4,
}

impl VinylMode {
    pub fn from_u8(v: u8) -> Self {
        match v {
            2 => Self::ArmResonance,
            3 => Self::TurntableResonance,
            4 => Self::SurfaceNoise,
            _ => Self::Standard,
        }
    }
}

#[inline]
pub fn db_to_lin(db: f32) -> f32 {
    if db <= -100.0 {
        0.0
    } else {
        10.0_f64.powf(db as f64 / 20.0) as f32
    }
}

const ARM_A_FREQ: f32 = 10.5;
const ARM_B_FREQ: f32 = 12.5;
const STYLUS_FREQ: f32 = 0.70;

// Exact Sony NW-WM1A Stylus Scratch waveform 9 ROM tables (libSoundServiceFw.so @ 0x2a4994)
#[allow(clippy::excessive_precision)]
const WF9_44K_48K: &[f32] = &[
    0.0, 2.4438001e-05, -5.5431999e-05, 9.4533003e-05, -0.000144362, 0.000208378,
    -0.00029194399, 0.00040388099, -0.00055921101, 0.00078642397, -0.0011465549, 0.001791239,
    -0.003153563, 0.034980778, 0.023828868, -0.012006999, -0.00286448, 0.0054608588,
    0.001154542, -0.0052235131, 0.0021612649, 0.0021891601, -0.001806021, -0.001604915,
    0.0026336911, -0.00026202199, -0.001624584, 0.00071918999, 0.0011127, -0.00091362,
    -0.00043106099, 0.00077271502, 5.4840002e-06, -0.00049424201, 0.00015258801, 0.000189781,
    -0.000117779, -3.7909002e-05, 3.6359001e-05, 1.19e-07,
];

#[allow(clippy::excessive_precision)]
const WF9_88K_96K: &[f32] = &[
    0.0, 0.026307587, 0.046818741, 0.031702403, 0.013027431, -0.0025962589,
    -0.010605575, -0.010228039, -0.004308105, 0.002540112, 0.0063835392, 0.0057402859,
    0.001858354, -0.0024487979, -0.0046099429, -0.003693939, -0.00069153297, 0.0023254161,
    0.003553153, 0.0024776461, 2.0862e-05, -0.0021744971, -0.002805949, -0.001655102,
    0.00039398699, 0.0020010469, 0.0022256379, 0.001060248, -0.00065243302, -0.001811028,
    -0.001751542, -0.00061595399, 0.00080454402, 0.001610279, 0.0013544559, 0.00028145299,
    -0.00083601498, -0.001264572, -0.00086629402, -2.5748999e-05, 0.00067389, 0.000841022,
    0.00047910199, -8.9048997e-05, -0.00048112901, -0.000502348, -0.000226259, 0.000108957,
    0.000287175, 0.00024580999, 7.7962999e-05,
];

#[allow(clippy::excessive_precision)]
const WF9_176K_192K: &[f32] = &[
    0.0, 0.026313545, 0.051139124, 0.046826843, 0.040125135, 0.031701569,
    0.022374634, 0.013018133, 0.0044605741, -0.0026078229, -0.0077075972, -0.010612251,
    -0.011358739, -0.010225297, -0.0076780329, -0.0042979722, -0.000699759, 0.002551079,
    0.0050077438, 0.0063884272, 0.0066010961, 0.0057358751, 0.0040361891, 0.001847744,
    -0.000440598, -0.0024590499, -0.0039112568, -0.004613162, -0.0045130262, -0.003688097,
    -0.00232482, -0.00068068499, 0.00096058898, 0.002334595, 0.003237725, 0.003554821,
    0.003271342, 0.002470732, 0.001314163, 1.0014e-05, -0.001220703, -0.002182246,
    -0.0027332311, -0.002805949, -0.002414465, -0.001647473, -0.00064945198, 0.000404358,
    0.001338959, 0.0020074849, 0.0023133759, 0.0022242069, 0.001773596, 0.001052141,
    0.00019097301, -0.00066208799, -0.001367569, -0.001816035, -0.001945734, -0.001749039,
    -0.001272917, -0.00060772902, 0.000126839, 0.00078392, 0.00126195, 0.001496792,
    0.001468897, 0.001203776, 0.00076317799, 0.00023341201, -0.00029158601, -0.000726461,
    -0.001007319, -0.001100779, -0.001006842, -0.00075674098, -0.00040483501, -1.7165999e-05,
    0.000339508, 0.00060915999, 0.000755549, 0.000765562, 0.00065016799, 0.00043964401,
    0.000177622, -8.7975997e-05, -0.000313044, -0.00046443901, -0.000524998, -0.00049376499,
    -0.00038552299, -0.000226498, -4.8399001e-05, 0.000117064, 0.00024366401, 0.00031542801,
    0.00032663299, 0.00028324101, 0.000199556, 9.4891002e-05, -1.0014e-05, -9.7513002e-05,
    -0.000154972, -0.000177383, -0.00016641599, -0.00012993799, -7.8917001e-05, -2.5511001e-05,
    2.0027001e-05, 5.0545001e-05, 6.3419e-05, 6.0319999e-05, 4.6015e-05, 2.718e-05,
    1.049e-05, 7.15e-07,
];

/// Double-precision Transposed Direct Form II stereo biquad.
/// Preserves numerical stability for low-frequency poles (20-120 Hz) even at 352.8/384 kHz.
#[derive(Debug, Clone, Default)]
struct StereoBiquad {
    b0: f64,
    b1: f64,
    b2: f64,
    // Stored as positive feedback signs (y = b0*x + ... + a1*y1 + a2*y2),
    // matching TDF-II recurrence z1 = b1*x + a1*y + z2; z2 = b2*x + a2*y.
    a1: f64,
    a2: f64,
    z1_l: f64,
    z2_l: f64,
    z1_r: f64,
    z2_r: f64,
}

impl StereoBiquad {
    fn new() -> Self {
        let mut s = Self::default();
        s.set_bypass();
        s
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

    fn set_lpf1(&mut self, fs: u32, fc: f64) {
        if fc >= (fs as f64) * 0.5 {
            self.set_bypass();
            return;
        }
        let k = (PI * fc / fs as f64).tan();
        let p = (1.0 - k) / (1.0 + k);
        let b = (1.0 - p) * 0.5;
        self.b0 = b;
        self.b1 = b;
        self.b2 = 0.0;
        self.a1 = p;
        self.a2 = 0.0;
    }

    fn set_lpf2(&mut self, fs: u32, fc: f64, q: f64) {
        if fc >= (fs as f64) * 0.5 || q <= 0.0 {
            self.set_bypass();
            return;
        }
        let w0 = 2.0 * PI * fc / fs as f64;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let beta = (1.0 - alpha) / (1.0 + alpha);
        let c_b1 = (1.0 + beta) * (1.0 - cos_w0) * 0.5;
        let c_b0 = c_b1 * 0.5;
        self.b0 = c_b0;
        self.b1 = c_b1;
        self.b2 = c_b0;
        self.a1 = (1.0 + beta) * cos_w0;
        self.a2 = -beta;
    }

    fn set_peaking(&mut self, fs: u32, fc: f64, gain_db: f64, q: f64) {
        if fc >= (fs as f64) * 0.5 || q <= 0.0 {
            self.set_bypass();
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
        self.a1 = (2.0 * cos_w0) / a0;
        self.a2 = (alpha / a - 1.0) / a0;
    }

    #[inline]
    fn step_l(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1_l;
        self.z1_l = self.b1 * x + self.a1 * y + self.z2_l;
        self.z2_l = self.b2 * x + self.a2 * y;
        y
    }

    #[inline]
    fn step_r(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1_r;
        self.z1_r = self.b1 * x + self.a1 * y + self.z2_r;
        self.z2_r = self.b2 * x + self.a2 * y;
        y
    }
}

#[derive(Debug, Clone)]
struct RecursiveSineOsc {
    period: usize,
    s1: f64,
    c2: f64,
    y_prev2: f64,
    y_prev1: f64,
    count: usize,
}

impl RecursiveSineOsc {
    fn new() -> Self {
        Self {
            period: 1,
            s1: 0.0,
            c2: 2.0,
            y_prev2: 0.0,
            y_prev1: 0.0,
            count: 0,
        }
    }

    fn configure(&mut self, fs: u32, freq_hz: f32) {
        self.period = ((fs as f32 / freq_hz) as usize).max(1);
        let w = 2.0 * PI / self.period as f64;
        self.s1 = w.sin();
        self.c2 = 2.0 * w.cos();
        self.reset();
    }

    fn reset(&mut self) {
        self.y_prev2 = 0.0;
        self.y_prev1 = self.s1;
        self.count = 0;
    }

    #[inline]
    fn next(&mut self) -> f32 {
        let out = self.y_prev2 as f32;
        let next_val = self.c2 * self.y_prev1 - self.y_prev2;
        self.y_prev2 = self.y_prev1;
        self.y_prev1 = next_val;
        self.count += 1;
        if self.count >= self.period {
            self.count = 0;
            self.y_prev2 = 0.0;
            self.y_prev1 = self.s1;
        }
        out
    }
}

pub struct RealVinylDsp {
    enabled: bool,
    mode: VinylMode,
    sample_rate: u32,

    vib_gain: f64,
    arm_a_gain: f32,
    arm_b_gain: f32,
    stylus_gain: f64,
    mls_gain: f64,

    // Module 1: Vinyl Vibration
    vib_stages: [StereoBiquad; 7],
    vib_delay_l: Vec<f32>,
    vib_delay_r: Vec<f32>,
    vib_delay_idx: usize,

    // Module 2: Arm Resonance
    arm_osc_a: RecursiveSineOsc,
    arm_osc_b: RecursiveSineOsc,

    // Module 3: Stylus Scratch (Vec supports 2x interpolated 352.8/384 kHz table)
    stylus_wf: Vec<f32>,
    stylus_period: usize,
    sty_cnt_pos_l: usize,
    sty_cnt_neg_l: usize,
    sty_cnt_pos_r: usize,
    sty_cnt_neg_r: usize,
    stylus_lpf: StereoBiquad,

    // Module 4: Surface Noise
    r31_l: u32,
    r31_r: u32,
    r29_l: u32,
    r29_r: u32,
    noise_stages: [StereoBiquad; 3],
}

impl RealVinylDsp {
    pub fn new(sample_rate: u32) -> Self {
        let mut dsp = Self {
            enabled: false,
            mode: VinylMode::Standard,
            sample_rate: 44100,
            vib_gain: db_to_lin(-31.5) as f64,
            arm_a_gain: db_to_lin(-54.0),
            arm_b_gain: db_to_lin(-60.0),
            stylus_gain: db_to_lin(-48.0) as f64,
            mls_gain: db_to_lin(-48.5) as f64,
            vib_stages: std::array::from_fn(|_| StereoBiquad::new()),
            vib_delay_l: vec![0.0; 1],
            vib_delay_r: vec![0.0; 1],
            vib_delay_idx: 0,
            arm_osc_a: RecursiveSineOsc::new(),
            arm_osc_b: RecursiveSineOsc::new(),
            stylus_wf: WF9_44K_48K.to_vec(),
            stylus_period: 63000,
            sty_cnt_pos_l: 0,
            sty_cnt_neg_l: 0,
            sty_cnt_pos_r: 0,
            sty_cnt_neg_r: 0,
            stylus_lpf: StereoBiquad::new(),
            r31_l: 0x0000_4060,
            r31_r: 0x2030_80C0,
            r29_l: 0x0000_4040,
            r29_r: 0x0FF0_0000,
            noise_stages: std::array::from_fn(|_| StereoBiquad::new()),
        };
        dsp.configure(sample_rate);
        dsp
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub fn mode(&self) -> VinylMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: VinylMode) {
        self.mode = mode;
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn configure(&mut self, fs: u32) {
        let fs = if fs == 0 { 44100 } else { fs };
        self.sample_rate = fs;

        // Module 1: 7-stage IIR + 12 ms delay (rounded to even, matching RealVinyl 0x15e5c4)
        self.vib_stages[0].set_peaking(fs, 50.0, 13.0, 3.0);
        self.vib_stages[1].set_peaking(fs, 120.0, 6.0, 9.0);
        self.vib_stages[2].set_peaking(fs, 175.0, -12.0, 2.5);
        self.vib_stages[3].set_peaking(fs, 342.0, -10.0, 5.0);
        self.vib_stages[4].set_peaking(fs, 400.0, 5.0, 9.0);
        self.vib_stages[5].set_peaking(fs, 632.0, 9.0, 9.0);
        self.vib_stages[6].set_lpf2(fs, 200.0, FRAC_1_SQRT_2);

        let delay_samples = ((((fs as u64) * 12000 + 500_000) / 1_000_000) as usize) & !1;
        let len = delay_samples.max(1);
        self.vib_delay_l.resize(len, 0.0);
        self.vib_delay_r.resize(len, 0.0);

        // Module 2: Arm Resonance oscillators
        self.arm_osc_a.configure(fs, ARM_A_FREQ);
        self.arm_osc_b.configure(fs, ARM_B_FREQ);

        // Module 3: Stylus Scratch ROM table + 20 kHz LPF
        // At 352.8/384 kHz, 2x linear-interpolate WF9_176K_192K so impulse duration/pitch stays exact.
        self.stylus_wf = if fs >= 352_800 {
            let mut up = Vec::with_capacity(WF9_176K_192K.len() * 2);
            for w in WF9_176K_192K.windows(2) {
                up.push(w[0]);
                up.push(0.5 * (w[0] + w[1]));
            }
            if let Some(&last) = WF9_176K_192K.last() {
                up.push(last);
            }
            up
        } else if fs >= 176_400 {
            WF9_176K_192K.to_vec()
        } else if fs >= 88_200 {
            WF9_88K_96K.to_vec()
        } else {
            WF9_44K_48K.to_vec()
        };
        self.stylus_period = ((fs as f32 / STYLUS_FREQ) as usize).max(1);
        self.stylus_lpf.set_lpf2(fs, 20000.0, FRAC_1_SQRT_2);

        // Module 4: Surface Noise Branch A 3-stage IIR
        self.noise_stages[0].set_lpf1(fs, 20.0);
        self.noise_stages[1].set_peaking(fs, 1200.0, -7.0, 0.53);
        self.noise_stages[2].set_lpf2(fs, 20000.0, 2.7);

        self.reset();
    }

    pub fn reset(&mut self) {
        for s in &mut self.vib_stages {
            s.reset();
        }
        self.vib_delay_l.fill(0.0);
        self.vib_delay_r.fill(0.0);
        self.vib_delay_idx = 0;

        self.arm_osc_a.reset();
        self.arm_osc_b.reset();

        self.sty_cnt_pos_l = 0;
        self.sty_cnt_neg_l = ((self.stylus_period as f32 * 0.5) as usize) % self.stylus_period;
        self.sty_cnt_pos_r = ((self.stylus_period as f32 * 0.25) as usize) % self.stylus_period;
        self.sty_cnt_neg_r = ((self.stylus_period as f32 * 0.75) as usize) % self.stylus_period;
        self.stylus_lpf.reset();

        // Exact Sony default MLS LFSR seeds (EffectUpdateRealVinyl @ 0x15e520)
        self.r31_l = 0x0000_4060;
        self.r31_r = 0x2030_80C0;
        self.r29_l = 0x0000_4040;
        self.r29_r = 0x0FF0_0000;
        for s in &mut self.noise_stages {
            s.reset();
        }
    }

    /// Process interleaved stereo f32 PCM in place without premature intermediate hard clipping.
    /// Final output limiting/clamping is performed once at the end of `DspChain`.
    pub fn process_f32(&mut self, pcm: &mut [f32]) {
        if !self.enabled || pcm.len() < 2 {
            return;
        }
        let use_vib = matches!(self.mode, VinylMode::Standard | VinylMode::TurntableResonance);
        let use_arm = matches!(self.mode, VinylMode::Standard | VinylMode::ArmResonance);
        let use_stylus = matches!(self.mode, VinylMode::Standard | VinylMode::SurfaceNoise);
        let use_noise = matches!(self.mode, VinylMode::Standard | VinylMode::SurfaceNoise);
        let wf_len = self.stylus_wf.len();
        let delay_len = self.vib_delay_l.len();

        for frame in pcm.chunks_exact_mut(2) {
            let mut out_l = frame[0];
            let mut out_r = frame[1];

            if use_vib {
                let mut v_l = out_l as f64 * self.vib_gain;
                let mut v_r = out_r as f64 * self.vib_gain;
                for stage in &mut self.vib_stages {
                    v_l = stage.step_l(v_l);
                    v_r = stage.step_r(v_r);
                }
                let idx = self.vib_delay_idx;
                let d_l = self.vib_delay_l[idx];
                let d_r = self.vib_delay_r[idx];
                self.vib_delay_l[idx] = v_l as f32;
                self.vib_delay_r[idx] = v_r as f32;
                self.vib_delay_idx = if idx + 1 >= delay_len { 0 } else { idx + 1 };
                out_l += d_l;
                out_r += d_r;
            }

            if use_arm {
                let arm = self.arm_a_gain * self.arm_osc_a.next()
                    + self.arm_b_gain * self.arm_osc_b.next();
                out_l += arm;
                out_r -= arm; // Out-of-phase vertical groove warp
            }

            if use_stylus {
                let mut s_l = 0.0_f64;
                let mut s_r = 0.0_f64;
                self.sty_cnt_pos_l += 1;
                if self.sty_cnt_pos_l >= self.stylus_period {
                    self.sty_cnt_pos_l = 0;
                }
                if self.sty_cnt_pos_l < wf_len {
                    s_l += self.stylus_wf[self.sty_cnt_pos_l] as f64;
                }
                self.sty_cnt_neg_l += 1;
                if self.sty_cnt_neg_l >= self.stylus_period {
                    self.sty_cnt_neg_l = 0;
                }
                if self.sty_cnt_neg_l < wf_len {
                    s_l -= self.stylus_wf[self.sty_cnt_neg_l] as f64;
                }

                self.sty_cnt_pos_r += 1;
                if self.sty_cnt_pos_r >= self.stylus_period {
                    self.sty_cnt_pos_r = 0;
                }
                if self.sty_cnt_pos_r < wf_len {
                    s_r += self.stylus_wf[self.sty_cnt_pos_r] as f64;
                }
                self.sty_cnt_neg_r += 1;
                if self.sty_cnt_neg_r >= self.stylus_period {
                    self.sty_cnt_neg_r = 0;
                }
                if self.sty_cnt_neg_r < wf_len {
                    s_r -= self.stylus_wf[self.sty_cnt_neg_r] as f64;
                }

                s_l = self.stylus_lpf.step_l(s_l) * self.stylus_gain;
                s_r = self.stylus_lpf.step_r(s_r) * self.stylus_gain;
                out_l += s_l as f32;
                out_r += s_r as f32;
            }

            if use_noise {
                let b_l = (self.r31_l & 1) + (self.r29_l & 1);
                let b_r = (self.r31_r & 1) + (self.r29_r & 1);
                let mut n_l = match b_l {
                    0 => -self.mls_gain,
                    2 => self.mls_gain,
                    _ => 0.0,
                };
                let mut n_r = match b_r {
                    0 => -self.mls_gain,
                    2 => self.mls_gain,
                    _ => 0.0,
                };

                self.r31_l = ((((self.r31_l << 27) & 0x4000_0000) ^ ((self.r31_l & 1) << 30))
                    | (self.r31_l >> 1))
                    & 0x7FFF_FFFF;
                self.r31_r = ((((self.r31_r << 27) & 0x4000_0000) ^ ((self.r31_r & 1) << 30))
                    | (self.r31_r >> 1))
                    & 0x7FFF_FFFF;
                self.r29_l = ((((self.r29_l << 26) & 0x1000_0000) ^ ((self.r29_l & 1) << 28))
                    | (self.r29_l >> 1))
                    & 0x1FFF_FFFF;
                self.r29_r = ((((self.r29_r << 26) & 0x1000_0000) ^ ((self.r29_r & 1) << 28))
                    | (self.r29_r >> 1))
                    & 0x1FFF_FFFF;

                for stage in &mut self.noise_stages {
                    n_l = stage.step_l(n_l);
                    n_r = stage.step_r(n_r);
                }
                out_l += n_l as f32;
                out_r += n_r as f32;
            }

            frame[0] = out_l;
            frame[1] = out_r;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bypass_when_disabled() {
        let mut dsp = RealVinylDsp::new(96000);
        let orig = vec![0.25_f32, -0.5, 0.75, -0.125];
        let mut buf = orig.clone();
        dsp.process_f32(&mut buf);
        assert_eq!(buf, orig);
    }

    #[test]
    fn all_four_modes_produce_finite_distinct_output() {
        for &fs in &[44100u32, 48000, 96000, 192000, 384000] {
            for mode in [
                VinylMode::Standard,
                VinylMode::ArmResonance,
                VinylMode::TurntableResonance,
                VinylMode::SurfaceNoise,
            ] {
                let mut dsp = RealVinylDsp::new(fs);
                dsp.set_enabled(true);
                dsp.set_mode(mode);
                let frames = 6000usize;
                let mut buf = vec![0.0_f32; frames * 2];
                for i in 0..frames {
                    let s = (2.0 * PI * 100.0 * i as f64 / fs as f64).sin() as f32 * 0.5;
                    buf[i * 2] = s;
                    buf[i * 2 + 1] = s;
                }
                let orig = buf.clone();
                dsp.process_f32(&mut buf);
                assert!(buf.iter().all(|v| v.is_finite() && v.abs() < 2.0));
                let diff: f32 = buf
                    .iter()
                    .zip(orig.iter())
                    .map(|(a, b)| (a - b).abs())
                    .sum();
                assert!(diff > 1e-4, "mode {:?} at {}Hz made no change", mode, fs);
            }
        }
    }

    #[test]
    fn arm_resonance_is_anti_phase() {
        let mut dsp = RealVinylDsp::new(48000);
        dsp.set_enabled(true);
        dsp.set_mode(VinylMode::ArmResonance);
        let mut buf = vec![0.0_f32; 2000];
        dsp.process_f32(&mut buf);
        let mut energy = 0.0_f32;
        for frame in buf.chunks_exact(2) {
            assert!((frame[0] + frame[1]).abs() < 1e-7);
            energy += frame[0].abs();
        }
        assert!(energy > 1e-3);
    }
}
