//! Multi-rate Blackman-Harris windowed-sinc LUT FIR DSD-to-PCM decimator.
//! Supports DSD64 (2.8224 / 3.072 MHz), DSD128 (5.6448 / 6.144 MHz),
//! DSD256 (11.2896 / 12.288 MHz), and DSD512 (22.5792 / 24.576 MHz).
//!
//! Dynamically sizes the history buffer to `4 * bytes_per_out_sample` (minimum 16 bytes = 128 taps,
//! up to 64 bytes = 512 taps for DSD512) so input DSD bytes are NEVER overwritten before convolution
//! and ultrasonic DSD noise shaping is strongly attenuated across every decimation ratio.

use std::f64::consts::PI;

pub struct DsdToPcm {
    /// Decimation factor in DSD bytes per output PCM sample (2 = 16x, 4 = 32x, 8 = 64x, 16 = 128x).
    bytes_per_out_sample: usize,
    /// Number of DSD bytes in the FIR window (always >= 4 * bytes_per_out_sample).
    num_bytes: usize,
    /// Precomputed lookup tables: `lut[stage][byte_val]` = weighted sum of 8 +/-1 DSD bits.
    lut: Vec<[f32; 256]>,
    hist_l: Vec<u8>,
    hist_r: Vec<u8>,
    hist_pos: usize,
    gain: f32,
}

impl DsdToPcm {
    /// Chooses an exact integer-ratio target PCM rate matching the source DSD clock family
    /// (44.1 kHz family -> 88.2 / 176.4 kHz; 48 kHz family -> 96 / 192 kHz).
    pub fn recommended_pcm_rate(dsd_sample_rate: u32) -> u32 {
        let is_48k_family = dsd_sample_rate.is_multiple_of(48_000) && !dsd_sample_rate.is_multiple_of(44_100);
        if is_48k_family {
            if dsd_sample_rate >= 6_144_000 {
                192_000
            } else {
                96_000
            }
        } else if dsd_sample_rate >= 5_644_800 {
            176_400
        } else {
            88_200
        }
    }

    pub fn new(dsd_sample_rate: u32, target_pcm_rate: u32) -> Self {
        let ratio = (dsd_sample_rate / target_pcm_rate.max(44_100)).max(16) as usize;
        let bytes_per_out = (ratio / 8).max(2);
        // 4x oversampled FIR span (128 taps for 16x/32x, 256 taps for 64x, 512 taps for 128x DSD512)
        let num_bytes = (bytes_per_out * 4).max(16);
        let num_taps = num_bytes * 8;

        // Sharp low-pass cutoff below Nyquist and below DSD noise-shaping rise (~36 kHz / 44 kHz)
        let cutoff_hz = (target_pcm_rate as f64 * 0.38).min(45_000.0);
        let fc_norm = cutoff_hz / dsd_sample_rate as f64;

        let mut coeffs = vec![0.0_f64; num_taps];
        let m = (num_taps - 1) as f64;
        let mut sum = 0.0_f64;
        for (n, coeff) in coeffs.iter_mut().enumerate() {
            let x = n as f64 - m * 0.5;
            let sinc = if x.abs() < 1e-12 {
                2.0 * fc_norm
            } else {
                (2.0 * PI * fc_norm * x).sin() / (PI * x)
            };
            // 4-term Blackman-Harris window (~92 dB sidelobe attenuation)
            let w_arg = 2.0 * PI * n as f64 / m;
            let win = 0.35875 - 0.48829 * w_arg.cos() + 0.14128 * (2.0 * w_arg).cos()
                - 0.01168 * (3.0 * w_arg).cos();
            let v = sinc * win;
            *coeff = v;
            sum += v;
        }
        let norm = if sum.abs() > 1e-12 { 1.0 / sum } else { 1.0 };
        for c in &mut coeffs {
            *c *= norm;
        }

        // Build byte lookup tables (MSB first: bit 7 is earliest in time within each byte)
        let mut lut = vec![[0.0_f32; 256]; num_bytes];
        for (stage, table) in lut.iter_mut().enumerate() {
            let base = stage * 8;
            for (val, slot) in table.iter_mut().enumerate() {
                let mut acc = 0.0_f64;
                for bit in 0..8usize {
                    let b = (val >> (7 - bit)) & 1;
                    let sample = if b != 0 { 1.0 } else { -1.0 };
                    acc += sample * coeffs[base + bit];
                }
                *slot = acc as f32;
            }
        }

        Self {
            bytes_per_out_sample: bytes_per_out,
            num_bytes,
            lut,
            hist_l: vec![0x69; num_bytes], // 0x69 = DC-zero DSD silence pattern
            hist_r: vec![0x69; num_bytes],
            hist_pos: 0,
            gain: 1.0,
        }
    }

    pub fn num_taps(&self) -> usize {
        self.num_bytes * 8
    }

    pub fn reset(&mut self) {
        self.hist_l.fill(0x69);
        self.hist_r.fill(0x69);
        self.hist_pos = 0;
    }

    /// Converts MSB-first planar DSD bytes (`left_bytes`, `right_bytes` of equal length)
    /// into interleaved stereo f32 PCM appended to `out_pcm`.
    ///
    /// Output is unclipped floating point (to preserve headroom for downstream DSP);
    /// callers bypassing `DspChain`'s limiter (e.g. `direct_source`) must clamp to `[-1.0, 1.0]`.
    pub fn convert(&mut self, left_bytes: &[u8], right_bytes: &[u8], out_pcm: &mut Vec<f32>) {
        let n = left_bytes.len().min(right_bytes.len());
        let step = self.bytes_per_out_sample;
        let nb = self.num_bytes;
        let mut i = 0;
        while i + step <= n {
            for k in 0..step {
                self.hist_l[self.hist_pos] = left_bytes[i + k];
                self.hist_r[self.hist_pos] = right_bytes[i + k];
                self.hist_pos += 1;
                if self.hist_pos >= nb {
                    self.hist_pos = 0;
                }
            }
            let mut acc_l = 0.0_f32;
            let mut acc_r = 0.0_f32;
            let mut idx = self.hist_pos;
            for table in &self.lut {
                acc_l += table[self.hist_l[idx] as usize];
                acc_r += table[self.hist_r[idx] as usize];
                idx += 1;
                if idx >= nb {
                    idx = 0;
                }
            }
            out_pcm.push(acc_l * self.gain);
            out_pcm.push(acc_r * self.gain);
            i += step;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recommended_pcm_rate_respects_clock_families() {
        assert_eq!(DsdToPcm::recommended_pcm_rate(2_822_400), 88_200);
        assert_eq!(DsdToPcm::recommended_pcm_rate(5_644_800), 176_400);
        assert_eq!(DsdToPcm::recommended_pcm_rate(22_579_200), 176_400);
        assert_eq!(DsdToPcm::recommended_pcm_rate(3_072_000), 96_000);
        assert_eq!(DsdToPcm::recommended_pcm_rate(6_144_000), 192_000);
    }

    #[test]
    fn dsd_silence_decimates_near_zero_all_rates() {
        for &(dsd_sr, pcm_sr) in &[
            (2_822_400u32, 88_200u32),
            (5_644_800, 176_400),
            (11_289_600, 176_400),
            (22_579_200, 176_400),
            (3_072_000, 96_000),
        ] {
            let mut dec = DsdToPcm::new(dsd_sr, pcm_sr);
            assert!(dec.num_taps() >= 128);
            let l = vec![0x69u8; 2048];
            let r = vec![0x69u8; 2048];
            let mut out = Vec::new();
            dec.convert(&l, &r, &mut out);
            assert!(!out.is_empty());
            let max_abs = out.iter().map(|v| v.abs()).fold(0.0_f32, f32::max);
            assert!(
                max_abs < 0.005,
                "DSD {}->{} silence peak too high: {}",
                dsd_sr,
                pcm_sr,
                max_abs
            );
        }
    }

    #[test]
    fn dsd512_preserves_full_input_window_without_overwrite() {
        // DSD512 (22.5792 MHz -> 176.4 kHz): bytes_per_out_sample = 16, window = 64 bytes (512 taps).
        // Put a pulse in the first 8 bytes of a 16-byte chunk; old 8-byte buffer dropped it completely.
        let mut dec = DsdToPcm::new(22_579_200, 176_400);
        assert_eq!(dec.num_taps(), 512);
        let mut l = vec![0x69u8; 16 * 16];
        let r = vec![0x69u8; 16 * 16];
        // Put all-ones strictly in the FIRST 8 bytes of chunk #4 (bytes 64..72)
        for b in &mut l[64..72] {
            *b = 0xFF;
        }
        let mut out = Vec::new();
        dec.convert(&l, &r, &mut out);
        let max_l = out
            .as_chunks::<2>()
            .0
            .iter()
            .map(|f| f[0].abs())
            .fold(0.0_f32, f32::max);
        assert!(
            max_l > 0.1,
            "DSD512 first-half bytes were dropped! max_l={}",
            max_l
        );
    }

    #[test]
    fn dsd_all_ones_decimates_to_unity_dsd64_through_dsd512() {
        for &(dsd_sr, pcm_sr) in &[
            (2_822_400u32, 88_200u32),
            (11_289_600, 176_400),
            (22_579_200, 176_400),
        ] {
            let mut dec = DsdToPcm::new(dsd_sr, pcm_sr);
            let l = vec![0xFFu8; 1024];
            let r = vec![0x00u8; 1024];
            let mut out = Vec::new();
            dec.convert(&l, &r, &mut out);
            let last_l = out[out.len() - 2];
            let last_r = out[out.len() - 1];
            assert!((last_l - 1.0).abs() < 1e-3, "sr={} got {}", dsd_sr, last_l);
            assert!((last_r + 1.0).abs() < 1e-3, "sr={} got {}", dsd_sr, last_r);
        }
    }
}
