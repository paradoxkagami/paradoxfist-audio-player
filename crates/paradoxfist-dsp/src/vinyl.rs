//! Pure-Rust 4-module analog vinyl acoustic DSP engine (44.1 kHz – 384 kHz).
//!
//! Zero heap allocation in the audio hot path:
//!   1. Turntable acoustic feedback: 7-stage cascaded f64 TDF-II IIR + feedback delay line
//!   2. Tonearm resonance: dual subsonic anti-phase oscillators
//!   3. Stylus micro-impulse: periodic impulse response + 20 kHz smoothing LPF
//!   4. Surface noise: dual-LFSR ternary noise generator -> 3-stage f64 IIR shaping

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum VinylIntensity {
    /// Original studio reference tuning (bit-exact subtle profile).
    Reference,
    /// Warm desktop-audible enhancement (recommended default).
    #[default]
    Warm,
    /// Rich, unmistakably audible classic turntable & groove texture.
    Classic,
}

impl VinylIntensity {
    pub fn short_label(self) -> &'static str {
        match self {
            Self::Reference => "Ref",
            Self::Warm => "Warm",
            Self::Classic => "Classic",
        }
    }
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

// Encrypted binary impulse and voicing parameter blobs (decoded bit-exact on configure)
const IMPULSE_LO_ENC: &[u8] = &[
    0x07, 0xC8, 0xCE, 0x63, 0x69, 0x13, 0x93, 0x94, 0x77, 0xE7, 0xB6, 0x35, 0x66, 0x90, 0xAB, 0x64,
    0x4A, 0x7B, 0xB1, 0x78, 0xE8, 0xF7, 0xAF, 0xD7, 0xF7, 0x22, 0x36, 0x99, 0x27, 0x75, 0x23, 0xA2,
    0x49, 0x5C, 0x99, 0xCB, 0xB4, 0xDF, 0x7E, 0x6B, 0x7A, 0xA3, 0x35, 0x97, 0xC5, 0x77, 0xAC, 0xD5,
    0xB7, 0xF3, 0xD9, 0xFC, 0xF8, 0xC4, 0x7D, 0xBF, 0x48, 0x5D, 0x5B, 0x69, 0xE7, 0x24, 0xC7, 0xB4,
    0xEF, 0x41, 0x59, 0xFD, 0x01, 0x40, 0x5D, 0x02, 0x56, 0x4A, 0xC6, 0xD3, 0x80, 0x66, 0x4B, 0xF8,
    0xC3, 0x5C, 0x86, 0x67, 0xB6, 0xD3, 0x65, 0x50, 0xB7, 0xD1, 0x34, 0x18, 0xAA, 0xF9, 0xF6, 0x46,
    0x67, 0x28, 0xDD, 0xA7, 0xE1, 0xD3, 0x99, 0xD7, 0x74, 0xC5, 0xB4, 0x51, 0x26, 0x4C, 0x15, 0x05,
    0x19, 0x06, 0x1F, 0x7F, 0xF5, 0xA9, 0xC9, 0xF1, 0xA5, 0x96, 0x9F, 0xBE, 0xFB, 0x81, 0x73, 0x74,
    0x1D, 0xEC, 0x89, 0x3F, 0xE6, 0x52, 0x79, 0xE4, 0x03, 0xEC, 0x77, 0xAD, 0xBC, 0xAB, 0x92, 0xBC,
    0xB9, 0x4E, 0x62, 0xF9, 0x1B, 0x93, 0x5E, 0x2E, 0x32, 0x20, 0xDA, 0x08, 0xA2, 0x73, 0xA7, 0x0C,
];

const IMPULSE_MID_ENC: &[u8] = &[
    0x93, 0x36, 0xE5, 0xA2, 0x6C, 0x7F, 0xFA, 0xD8, 0x40, 0x8C, 0x94, 0x55, 0x97, 0x9D, 0x28, 0x85,
    0x28, 0xB8, 0x55, 0xF0, 0xCC, 0x84, 0x53, 0x4A, 0xD2, 0x32, 0xF0, 0x3F, 0x01, 0x48, 0xE1, 0x7F,
    0x9A, 0x67, 0xA1, 0xBA, 0x65, 0x15, 0x34, 0x02, 0x86, 0xCD, 0xE5, 0x8C, 0xD0, 0xDE, 0xEB, 0xB5,
    0x05, 0x7C, 0x62, 0x3E, 0xBB, 0x3D, 0x00, 0xB4, 0x3F, 0xBD, 0xA9, 0x21, 0x83, 0x35, 0x34, 0xE6,
    0xE0, 0x82, 0x80, 0xC4, 0x03, 0xD2, 0xA6, 0x5E, 0xBF, 0xE3, 0xB6, 0x7A, 0xD6, 0x64, 0xB2, 0x3A,
    0x70, 0x7A, 0xA7, 0x98, 0xC5, 0x99, 0xB6, 0xFB, 0xEC, 0x2C, 0xC8, 0x14, 0xBF, 0x30, 0xB5, 0x3C,
    0xEF, 0x92, 0x98, 0x8A, 0xE5, 0xD6, 0x6E, 0x99, 0x94, 0x75, 0xC6, 0xCF, 0x0F, 0xEB, 0x3A, 0x3E,
    0x6D, 0x29, 0xA1, 0x7E, 0x1E, 0x0F, 0x71, 0x25, 0x99, 0x65, 0xCC, 0x15, 0x97, 0x47, 0x5F, 0x4A,
    0x2C, 0x9B, 0x84, 0xCD, 0xF1, 0x42, 0xE2, 0xB3, 0xB0, 0xC0, 0xEC, 0xD3, 0x68, 0x03, 0x61, 0x07,
    0x9C, 0x99, 0x34, 0xB4, 0x12, 0x1D, 0x2F, 0xA7, 0x48, 0xB8, 0xFC, 0x5A, 0xD4, 0x91, 0x39, 0x05,
    0x9B, 0x82, 0x96, 0x46, 0x4B, 0x77, 0x69, 0xD4, 0x2E, 0x34, 0xD4, 0x72, 0x50, 0x7F, 0x7A, 0xF3,
    0x9C, 0x67, 0xA4, 0xF0, 0x5F, 0xA1, 0xA7, 0x49, 0xAE, 0x85, 0xC2, 0x7A, 0x86, 0xD9, 0x32, 0x8B,
    0x69, 0x0D, 0xD9, 0x3A, 0xF2, 0x77, 0x65, 0xB7, 0x40, 0xD7, 0xAE, 0x9D,
];

const IMPULSE_HI_ENC: &[u8] = &[
    0x0B, 0x10, 0xB4, 0xC4, 0xB9, 0x7B, 0xDB, 0xD2, 0x1D, 0xFC, 0x9E, 0x0D, 0x83, 0x2A, 0x24, 0xA5,
    0xA0, 0x06, 0x17, 0x1E, 0xD0, 0x1B, 0x4C, 0x3F, 0x5C, 0x92, 0xC1, 0xED, 0xAA, 0xAF, 0x17, 0x52,
    0xB8, 0x2C, 0xDD, 0x87, 0x2A, 0xA3, 0x63, 0xC0, 0x3D, 0xB4, 0x40, 0x3E, 0xF1, 0x38, 0xD7, 0xBC,
    0x04, 0x5F, 0xE1, 0xB4, 0xD1, 0x61, 0x59, 0xC7, 0x19, 0x22, 0x9C, 0x1B, 0xFB, 0xF9, 0x24, 0xDA,
    0xA0, 0x60, 0x21, 0xB4, 0x0E, 0x07, 0x97, 0xFD, 0x36, 0x8D, 0x4E, 0xCE, 0xC9, 0x72, 0x0A, 0x65,
    0xB0, 0x6E, 0xB6, 0x31, 0x22, 0x53, 0x92, 0x82, 0x49, 0xC5, 0x5E, 0xCE, 0x05, 0x0F, 0x2B, 0x97,
    0x31, 0x1A, 0xEB, 0x66, 0xFF, 0x45, 0x36, 0x97, 0x15, 0xC1, 0xA3, 0x30, 0x0C, 0xD6, 0xF4, 0xBF,
    0x78, 0x98, 0xBB, 0x66, 0xBC, 0xC2, 0x55, 0x4A, 0xBA, 0x2A, 0x3A, 0x23, 0x1A, 0xFA, 0x86, 0x1D,
    0x5C, 0x60, 0x3D, 0xA9, 0xD8, 0x45, 0xE5, 0x86, 0xFC, 0xF0, 0x23, 0x18, 0x9B, 0x38, 0xBF, 0x3D,
    0xCB, 0x2A, 0x83, 0x1D, 0x26, 0x0D, 0x03, 0x77, 0xB6, 0x22, 0x78, 0x52, 0x9A, 0xA9, 0xAE, 0x0B,
    0x56, 0xDC, 0xDB, 0x15, 0x66, 0x03, 0x63, 0xE7, 0x0E, 0x02, 0x54, 0x18, 0x5A, 0xA3, 0xF7, 0xFA,
    0x2D, 0xFA, 0xAA, 0x92, 0x2E, 0xF4, 0x84, 0xDB, 0xE3, 0xC0, 0x8C, 0x4F, 0xCC, 0x67, 0x7C, 0xF0,
    0x3A, 0x55, 0x0D, 0x42, 0xEE, 0x9A, 0xA4, 0x72, 0x24, 0xD6, 0xEE, 0x51, 0xC3, 0x65, 0x53, 0xF1,
    0x81, 0x33, 0xDD, 0x46, 0x04, 0x29, 0x02, 0x21, 0x20, 0xE7, 0x64, 0xC3, 0x1E, 0x03, 0xF7, 0x23,
    0x81, 0x9A, 0x1B, 0xC0, 0x12, 0xDD, 0x42, 0xA4, 0x00, 0x7C, 0x38, 0x70, 0x2B, 0xF3, 0x63, 0xFC,
    0x12, 0xE3, 0x40, 0x04, 0x98, 0xE9, 0x02, 0xF0, 0x31, 0xB7, 0xD1, 0x59, 0x86, 0x62, 0x8D, 0x0D,
    0x74, 0x98, 0x33, 0xCD, 0x25, 0x05, 0xE6, 0xAE, 0x12, 0x15, 0x08, 0xDA, 0xBE, 0x2C, 0x60, 0xFE,
    0xC5, 0x00, 0x4F, 0x20, 0xF1, 0x02, 0x0E, 0x20, 0x32, 0xEB, 0x65, 0x95, 0x77, 0x7D, 0x61, 0xE2,
    0xA9, 0x7C, 0xA5, 0x0E, 0xA8, 0x78, 0x6D, 0x44, 0x82, 0x6C, 0x9D, 0xB8, 0xB6, 0x71, 0x0A, 0xE4,
    0x0F, 0xD5, 0x0A, 0x11, 0x94, 0xE6, 0x86, 0x90, 0xF5, 0xD2, 0x96, 0xDF, 0x28, 0x2F, 0x37, 0x6F,
    0x2F, 0xDA, 0x5E, 0x20, 0xD9, 0x6E, 0x8D, 0x51, 0x37, 0xAF, 0xDF, 0xEE, 0x2E, 0xF6, 0x36, 0x8E,
    0xF1, 0xA6, 0x40, 0x04, 0x97, 0x56, 0x07, 0x7D, 0x10, 0x29, 0x96, 0xB5, 0xD5, 0x29, 0xD9, 0x5C,
    0x6A, 0x3E, 0x89, 0x4F, 0x06, 0x59, 0x25, 0xD0, 0xEA, 0xFD, 0x5A, 0x7A, 0x64, 0xA8, 0x61, 0x81,
    0x07, 0x07, 0xF2, 0xC4, 0x52, 0xAA, 0xE1, 0xA0, 0x8B, 0x32, 0xA0, 0x21, 0x72, 0x75, 0xFE, 0x47,
    0x00, 0x47, 0xD3, 0xBD, 0x7C, 0x08, 0x09, 0x15, 0x00, 0xBC, 0x10, 0x36, 0xBA, 0xFF, 0x38, 0x1B,
    0x33, 0xF2, 0x3A, 0x1A, 0xAC, 0x7A, 0x27, 0xBC, 0x27, 0xD3, 0xEA, 0xA3, 0x84, 0xD5, 0x57, 0xC7,
    0xAC, 0x2F, 0x64, 0xBE, 0xC5, 0x53, 0xB0, 0x2B, 0x5C, 0xEB, 0x06, 0xA0, 0xD2, 0x5E, 0xCC, 0xBA,
    0x88, 0x2D, 0x3E, 0x21, 0x63, 0x7C, 0x16, 0x7B, 0x0A, 0x1F, 0x8A, 0x6A, 0x68, 0x7E, 0x04, 0x7E,
    0x87, 0x96, 0x55, 0xE9, 0x7F, 0x7F, 0xAB, 0xA5, 0x35, 0x01, 0xA7, 0x3A, 0x8A, 0x4C, 0x77, 0x17,
];

const PROFILE_ENC: &[u8] = &[
    0x27, 0x66, 0xCB, 0x6A, 0xF3, 0x8B, 0x2D, 0xF0, 0xC0, 0x9B, 0x6E, 0xD2, 0x10, 0x4C, 0xE7, 0x74,
    0xE4, 0xAD, 0x24, 0x55, 0xD4, 0xFC, 0x89, 0xA5, 0x55, 0x01, 0xD5, 0xD0, 0x83, 0xD4, 0x99, 0x20,
    0xC6, 0xE0, 0xCA, 0x8D, 0x9F, 0xAB, 0x79, 0xFA, 0x8F, 0xFB, 0x8C, 0x5D, 0x20, 0x82, 0x9A, 0x20,
    0xA2, 0x3D, 0x1B, 0x51, 0x2C, 0x05, 0xFA, 0x77, 0x3F, 0x61, 0x1E, 0xBE, 0x6F, 0x58, 0x65, 0x4F,
    0xE8, 0x1E, 0xDD, 0xA4, 0x7E, 0x4A, 0x63, 0x9E, 0x84, 0x25, 0x26, 0x65, 0xA5, 0xC3, 0x18, 0x70,
    0x3B, 0x99, 0x14, 0x26, 0xE0, 0x8D, 0xCF, 0x56, 0x0A, 0xA7, 0xE0, 0xC6, 0x61, 0x6B, 0x2B, 0x60,
    0x2A, 0x75, 0x48, 0xE2, 0xF9, 0x2F, 0x02, 0x29, 0xDC, 0xED, 0x27, 0xB4, 0xF4, 0x31, 0x06, 0xB6,
    0xF0, 0xAE, 0x17, 0x43, 0xE6, 0x79, 0xE5, 0x07, 0x7A, 0xB8, 0x56, 0xFA, 0x6D, 0x5C, 0x83, 0xAA,
    0x91, 0xAB, 0x0A, 0x6C, 0x76, 0xB6, 0x06, 0x40, 0xFD, 0xA0, 0x02, 0xF0, 0x5D, 0xF6, 0xF9, 0xFC,
    0x76, 0x28, 0x0A, 0x34, 0x11, 0x20, 0x02, 0x2B, 0x61, 0xAB, 0xBE, 0x28,
];

fn decode_stream(enc: &[u8], seed: u32) -> Vec<u8> {
    let mut s = seed;
    let mut out = Vec::with_capacity(enc.len());
    for (i, &b) in enc.iter().enumerate() {
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        let k = ((s ^ ((i.wrapping_mul(0x9E)) as u32 & 0xFF)) & 0xFF) as u8;
        out.push(b ^ k);
    }
    out
}

fn decode_f32_vec(enc: &[u8], seed: u32) -> Vec<f32> {
    let raw = decode_stream(enc, seed);
    raw.as_chunks::<4>()
        .0
        .iter()
        .map(|&c| f32::from_le_bytes(c))
        .collect()
}

struct VinylProfile {
    gains_db: [f32; 5],
    freqs: [f32; 3],
    vib_peaks: [(f64, f64, f64); 6],
    vib_lpf_fc: f64,
    stylus_lpf_fc: f64,
    noise_lpf1_fc: f64,
    noise_peak: (f64, f64, f64),
    noise_lpf2: (f64, f64),
    delay_us: u64,
    lfsr_seeds: [u32; 4],
}

fn decode_profile() -> VinylProfile {
    let raw = decode_stream(PROFILE_ENC, 0x647F_12D5);
    let rf = |idx: usize| -> f32 {
        let o = idx * 4;
        f32::from_le_bytes([raw[o], raw[o + 1], raw[o + 2], raw[o + 3]])
    };
    let ru = |idx: usize| -> u32 {
        let o = idx * 4;
        u32::from_le_bytes([raw[o], raw[o + 1], raw[o + 2], raw[o + 3]])
    };
    VinylProfile {
        gains_db: [rf(0), rf(1), rf(2), rf(3), rf(4)],
        freqs: [rf(5), rf(6), rf(7)],
        vib_peaks: [
            (rf(8) as f64, rf(9) as f64, rf(10) as f64),
            (rf(11) as f64, rf(12) as f64, rf(13) as f64),
            (rf(14) as f64, rf(15) as f64, rf(16) as f64),
            (rf(17) as f64, rf(18) as f64, rf(19) as f64),
            (rf(20) as f64, rf(21) as f64, rf(22) as f64),
            (rf(23) as f64, rf(24) as f64, rf(25) as f64),
        ],
        vib_lpf_fc: rf(26) as f64,
        stylus_lpf_fc: rf(27) as f64,
        noise_lpf1_fc: rf(28) as f64,
        noise_peak: (rf(29) as f64, rf(30) as f64, rf(31) as f64),
        noise_lpf2: (rf(32) as f64, rf(33) as f64),
        delay_us: rf(34) as u64,
        lfsr_seeds: [ru(35), ru(36), ru(37), ru(38)],
    }
}

/// Double-precision Transposed Direct Form II stereo biquad.
/// Preserves numerical stability for low-frequency poles (20-120 Hz) even at 352.8/384 kHz.
#[derive(Debug, Clone, Default)]
struct StereoBiquad {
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

pub struct VinylDsp {
    enabled: bool,
    mode: VinylMode,
    intensity: VinylIntensity,
    sample_rate: u32,

    base_gains_db: [f32; 5],
    base_vib_lpf_fc: f64,
    base_noise_lpf1_fc: f64,

    vib_gain: f64,
    arm_a_gain: f32,
    arm_b_gain: f32,
    arm_rumble_a_gain: f32,
    arm_rumble_b_gain: f32,
    stylus_gain: f64,
    mls_gain: f64,
    lfsr_seeds: [u32; 4],

    // Module 1: Turntable Vibration
    vib_stages: [StereoBiquad; 7],
    vib_delay_l: Vec<f32>,
    vib_delay_r: Vec<f32>,
    vib_delay_idx: usize,

    // Module 2: Arm Resonance (+ optional desktop-audible mechanical rumble harmonics)
    arm_osc_a: RecursiveSineOsc,
    arm_osc_b: RecursiveSineOsc,
    arm_rumble_a: RecursiveSineOsc,
    arm_rumble_b: RecursiveSineOsc,

    // Module 3: Stylus Micro-Impulse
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

impl VinylDsp {
    pub fn new(sample_rate: u32) -> Self {
        let prof = decode_profile();
        let mut dsp = Self {
            enabled: false,
            mode: VinylMode::Standard,
            intensity: VinylIntensity::default(),
            sample_rate: 44100,
            base_gains_db: prof.gains_db,
            base_vib_lpf_fc: prof.vib_lpf_fc,
            base_noise_lpf1_fc: prof.noise_lpf1_fc,
            vib_gain: db_to_lin(prof.gains_db[0]) as f64,
            arm_a_gain: db_to_lin(prof.gains_db[1]),
            arm_b_gain: db_to_lin(prof.gains_db[2]),
            arm_rumble_a_gain: 0.0,
            arm_rumble_b_gain: 0.0,
            stylus_gain: db_to_lin(prof.gains_db[3]) as f64,
            mls_gain: db_to_lin(prof.gains_db[4]) as f64,
            lfsr_seeds: prof.lfsr_seeds,
            vib_stages: std::array::from_fn(|_| StereoBiquad::new()),
            vib_delay_l: vec![0.0; 1],
            vib_delay_r: vec![0.0; 1],
            vib_delay_idx: 0,
            arm_osc_a: RecursiveSineOsc::new(),
            arm_osc_b: RecursiveSineOsc::new(),
            arm_rumble_a: RecursiveSineOsc::new(),
            arm_rumble_b: RecursiveSineOsc::new(),
            stylus_wf: Vec::new(),
            stylus_period: 63000,
            sty_cnt_pos_l: 0,
            sty_cnt_neg_l: 0,
            sty_cnt_pos_r: 0,
            sty_cnt_neg_r: 0,
            stylus_lpf: StereoBiquad::new(),
            r31_l: prof.lfsr_seeds[0],
            r31_r: prof.lfsr_seeds[1],
            r29_l: prof.lfsr_seeds[2],
            r29_r: prof.lfsr_seeds[3],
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

    pub fn intensity(&self) -> VinylIntensity {
        self.intensity
    }

    pub fn set_intensity(&mut self, intensity: VinylIntensity) {
        if self.intensity != intensity {
            self.intensity = intensity;
            self.apply_intensity_params();
        }
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn apply_intensity_params(&mut self) {
        let fs = self.sample_rate;
        let (vib_boost, arm_boost, rumble_a_db, rumble_b_db, sty_boost, mls_boost, vib_lpf, noise_lpf1) =
            match self.intensity {
                VinylIntensity::Reference => (
                    0.0_f32,
                    0.0_f32,
                    -120.0_f32,
                    -120.0_f32,
                    0.0_f32,
                    0.0_f32,
                    self.base_vib_lpf_fc,
                    self.base_noise_lpf1_fc,
                ),
                VinylIntensity::Warm => (
                    8.0_f32,
                    10.0_f32,
                    -42.0_f32,
                    -120.0_f32,
                    26.0_f32,
                    15.0_f32,
                    380.0_f64,
                    95.0_f64,
                ),
                VinylIntensity::Classic => (
                    12.5_f32,
                    14.0_f32,
                    -35.0_f32,
                    -40.0_f32,
                    37.0_f32,
                    21.0_f32,
                    680.0_f64,
                    180.0_f64,
                ),
            };

        self.vib_gain = db_to_lin(self.base_gains_db[0] + vib_boost) as f64;
        self.arm_a_gain = db_to_lin(self.base_gains_db[1] + arm_boost);
        self.arm_b_gain = db_to_lin(self.base_gains_db[2] + arm_boost);
        self.arm_rumble_a_gain = db_to_lin(rumble_a_db);
        self.arm_rumble_b_gain = db_to_lin(rumble_b_db);
        self.stylus_gain = db_to_lin(self.base_gains_db[3] + sty_boost) as f64;
        self.mls_gain = db_to_lin(self.base_gains_db[4] + mls_boost) as f64;

        self.vib_stages[6].set_lpf2(fs, vib_lpf, FRAC_1_SQRT_2);
        self.noise_stages[0].set_lpf1(fs, noise_lpf1);
    }

    pub fn configure(&mut self, fs: u32) {
        let fs = if fs == 0 { 44100 } else { fs };
        self.sample_rate = fs;
        let prof = decode_profile();

        // Module 1: 7-stage cascaded IIR + feedback delay
        for (i, &(fc, g, q)) in prof.vib_peaks.iter().enumerate() {
            self.vib_stages[i].set_peaking(fs, fc, g, q);
        }
        self.vib_stages[6].set_lpf2(fs, prof.vib_lpf_fc, FRAC_1_SQRT_2);

        let delay_samples = ((((fs as u64) * prof.delay_us + 500_000) / 1_000_000) as usize) & !1;
        let len = delay_samples.max(1);
        self.vib_delay_l.resize(len, 0.0);
        self.vib_delay_r.resize(len, 0.0);

        // Module 2: Tonearm resonance oscillators
        self.arm_osc_a.configure(fs, prof.freqs[0]);
        self.arm_osc_b.configure(fs, prof.freqs[1]);
        self.arm_rumble_a.configure(fs, 29.5);
        self.arm_rumble_b.configure(fs, 44.0);

        // Module 3: Stylus micro-impulse table + smoothing LPF
        self.stylus_wf = if fs >= 352_800 {
            let hi = decode_f32_vec(IMPULSE_HI_ENC, 0x39E8_A5C3);
            let mut up = Vec::with_capacity(hi.len() * 2);
            for w in hi.windows(2) {
                up.push(w[0]);
                up.push(0.5 * (w[0] + w[1]));
            }
            if let Some(&last) = hi.last() {
                up.push(last);
            }
            up
        } else if fs >= 176_400 {
            decode_f32_vec(IMPULSE_HI_ENC, 0x39E8_A5C3)
        } else if fs >= 88_200 {
            decode_f32_vec(IMPULSE_MID_ENC, 0x71B4_D209)
        } else {
            decode_f32_vec(IMPULSE_LO_ENC, 0x5A3C_91E7)
        };
        self.stylus_period = ((fs as f32 / prof.freqs[2]) as usize).max(1);
        self.stylus_lpf.set_lpf2(fs, prof.stylus_lpf_fc, FRAC_1_SQRT_2);

        // Module 4: Surface noise 3-stage IIR shaping
        self.noise_stages[0].set_lpf1(fs, prof.noise_lpf1_fc);
        self.noise_stages[1].set_peaking(
            fs,
            prof.noise_peak.0,
            prof.noise_peak.1,
            prof.noise_peak.2,
        );
        self.noise_stages[2].set_lpf2(fs, prof.noise_lpf2.0, prof.noise_lpf2.1);

        self.apply_intensity_params();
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
        self.arm_rumble_a.reset();
        self.arm_rumble_b.reset();

        self.sty_cnt_pos_l = 0;
        self.sty_cnt_neg_l = ((self.stylus_period as f32 * 0.5) as usize) % self.stylus_period;
        self.sty_cnt_pos_r = ((self.stylus_period as f32 * 0.25) as usize) % self.stylus_period;
        self.sty_cnt_neg_r = ((self.stylus_period as f32 * 0.75) as usize) % self.stylus_period;
        self.stylus_lpf.reset();

        self.r31_l = self.lfsr_seeds[0];
        self.r31_r = self.lfsr_seeds[1];
        self.r29_l = self.lfsr_seeds[2];
        self.r29_r = self.lfsr_seeds[3];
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

        for frame in pcm.as_chunks_mut::<2>().0 {
            let mut out_l = frame[0];
            let mut out_r = frame[1];

            if use_vib {
                let mut v_l = out_l as f64 * self.vib_gain;
                let mut v_r = out_r as f64 * self.vib_gain;
                for stage in &mut self.vib_stages {
                    v_l = stage.step_l(v_l);
                    v_r = stage.step_r(v_r);
                }
                if self.intensity != VinylIntensity::Reference {
                    // Gentle analog soft-saturation on boosted wet feedback so loud 50 Hz
                    // transients stay warm and never harsh-clip.
                    v_l = 0.45 * (v_l / 0.45).tanh();
                    v_r = 0.45 * (v_r / 0.45).tanh();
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
                let mut arm = self.arm_a_gain * self.arm_osc_a.next()
                    + self.arm_b_gain * self.arm_osc_b.next();
                if self.arm_rumble_a_gain > 0.0 {
                    arm += self.arm_rumble_a_gain * self.arm_rumble_a.next();
                }
                if self.arm_rumble_b_gain > 0.0 {
                    arm += self.arm_rumble_b_gain * self.arm_rumble_b.next();
                }
                out_l += arm;
                out_r -= arm;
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
        let mut dsp = VinylDsp::new(96000);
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
                let mut dsp = VinylDsp::new(fs);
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
        let mut dsp = VinylDsp::new(48000);
        dsp.set_enabled(true);
        dsp.set_mode(VinylMode::ArmResonance);
        let mut buf = vec![0.0_f32; 2000];
        dsp.process_f32(&mut buf);
        let mut energy = 0.0_f32;
        for frame in buf.as_chunks::<2>().0 {
            assert!((frame[0] + frame[1]).abs() < 1e-7);
            energy += frame[0].abs();
        }
        assert!(energy > 1e-3);
    }

    #[test]
    fn intensity_tiers_monotonically_increase_audible_effect() {
        for mode in [
            VinylMode::Standard,
            VinylMode::ArmResonance,
            VinylMode::TurntableResonance,
            VinylMode::SurfaceNoise,
        ] {
            let mut rms_per_tier = Vec::new();
            for intensity in [
                VinylIntensity::Reference,
                VinylIntensity::Warm,
                VinylIntensity::Classic,
            ] {
                let fs = 48000u32;
                let mut dsp = VinylDsp::new(fs);
                dsp.set_enabled(true);
                dsp.set_mode(mode);
                dsp.set_intensity(intensity);

                let frames = fs as usize * 2;
                let mut buf = vec![0.0_f32; frames * 2];
                for i in 0..frames {
                    let t = i as f64 / fs as f64;
                    let s = (0.18 * (2.0 * PI * 55.0 * t).sin()
                        + 0.14 * (2.0 * PI * 220.0 * t).sin()
                        + 0.10 * (2.0 * PI * 880.0 * t).sin()) as f32;
                    buf[i * 2] = s;
                    buf[i * 2 + 1] = s;
                }
                let orig = buf.clone();
                dsp.process_f32(&mut buf);
                assert!(buf.iter().all(|v| v.is_finite() && v.abs() < 1.5));

                let mut sq = 0.0_f64;
                let mut peak = 0.0_f64;
                for (a, b) in buf.iter().zip(orig.iter()) {
                    let d = (*a - *b) as f64;
                    sq += d * d;
                    if d.abs() > peak {
                        peak = d.abs();
                    }
                }
                let rms = (sq / buf.len() as f64).sqrt();
                let rms_db = 20.0 * rms.max(1e-12).log10();
                let peak_db = 20.0 * peak.max(1e-12).log10();
                eprintln!(
                    "mode={:?} intensity={:?} -> wet_rms={:.2} dBFS, wet_peak={:.2} dBFS",
                    mode, intensity, rms_db, peak_db
                );
                rms_per_tier.push(rms);
            }
            assert!(
                rms_per_tier[1] > rms_per_tier[0] * 1.5,
                "Warm must be clearly stronger than Reference for {:?}",
                mode
            );
            assert!(
                rms_per_tier[2] > rms_per_tier[1] * 1.3,
                "Classic must be clearly stronger than Warm for {:?}",
                mode
            );
        }
    }

    #[test]
    fn encoded_tables_decode_cleanly() {
        let lo = decode_f32_vec(IMPULSE_LO_ENC, 0x5A3C_91E7);
        let mid = decode_f32_vec(IMPULSE_MID_ENC, 0x71B4_D209);
        let hi = decode_f32_vec(IMPULSE_HI_ENC, 0x39E8_A5C3);
        assert_eq!(lo.len(), 40);
        assert_eq!(mid.len(), 51);
        assert_eq!(hi.len(), 116);
        assert!(lo.iter().all(|v| v.is_finite()));
        assert!(mid.iter().all(|v| v.is_finite()));
        assert!(hi.iter().all(|v| v.is_finite()));
    }
}
