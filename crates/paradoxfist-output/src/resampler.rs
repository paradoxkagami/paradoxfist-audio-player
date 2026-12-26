//! Anti-aliased stereo FFT resampler backed by `rubato::FftFixedIn`,
//! used in WASAPI Shared mode whenever track sample rate differs from Windows mixer rate.

use rubato::{FftFixedIn, Resampler};

pub struct StereoResampler {
    in_rate: u32,
    out_rate: u32,
    chunk_size: usize,
    resampler: Option<FftFixedIn<f32>>,
    in_l: Vec<f32>,
    in_r: Vec<f32>,
    out_buf: Vec<Vec<f32>>,
    frames_fed: u64,
    frames_emitted: u64,
}

impl StereoResampler {
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        if in_rate == out_rate || in_rate == 0 || out_rate == 0 {
            return Self {
                in_rate,
                out_rate,
                chunk_size: 1024,
                resampler: None,
                in_l: Vec::new(),
                in_r: Vec::new(),
                out_buf: Vec::new(),
                frames_fed: 0,
                frames_emitted: 0,
            };
        }
        let chunk_size = 1024usize;
        let resampler = FftFixedIn::<f32>::new(
            in_rate as usize,
            out_rate as usize,
            chunk_size,
            2,
            2,
        )
        .ok();
        let out_buf = resampler
            .as_ref()
            .map(|r| r.output_buffer_allocate(true))
            .unwrap_or_default();
        Self {
            in_rate,
            out_rate,
            chunk_size,
            resampler,
            in_l: Vec::with_capacity(chunk_size * 2),
            in_r: Vec::with_capacity(chunk_size * 2),
            out_buf,
            frames_fed: 0,
            frames_emitted: 0,
        }
    }

    pub fn is_passthrough(&self) -> bool {
        self.resampler.is_none()
    }

    pub fn reset(&mut self) {
        self.in_l.clear();
        self.in_r.clear();
        self.frames_fed = 0;
        self.frames_emitted = 0;
        if let Some(r) = self.resampler.as_mut() {
            r.reset();
        }
    }

    /// Feeds interleaved stereo `f32` samples and appends anti-aliased resampled
    /// interleaved stereo `f32` frames to `out`.
    pub fn process(&mut self, interleaved_in: &[f32], out: &mut Vec<f32>) {
        let Some(resampler) = self.resampler.as_mut() else {
            out.extend_from_slice(interleaved_in);
            return;
        };
        let in_frames = interleaved_in.len() / 2;
        if in_frames == 0 {
            return;
        }
        self.frames_fed += in_frames as u64;
        for frame in interleaved_in.as_chunks::<2>().0 {
            self.in_l.push(frame[0]);
            self.in_r.push(frame[1]);
        }
        while self.in_l.len() >= self.chunk_size {
            let needed = resampler.input_frames_next();
            if self.in_l.len() < needed {
                break;
            }
            let waves_in = [&self.in_l[..needed], &self.in_r[..needed]];
            if let Ok((_used, produced)) =
                resampler.process_into_buffer(&waves_in, &mut self.out_buf, None)
            {
                out.reserve(produced * 2);
                for i in 0..produced {
                    out.push(self.out_buf[0][i]);
                    out.push(self.out_buf[1][i]);
                }
                self.frames_emitted += produced as u64;
            }
            self.in_l.drain(..needed);
            self.in_r.drain(..needed);
        }
    }

    /// Flushes trailing buffered frames AND drains `FftFixedIn`'s internal overlap-add
    /// `output_delay()` frames at EOF so track endings are never truncated.
    pub fn flush(&mut self, out: &mut Vec<f32>) {
        let Some(resampler) = self.resampler.as_mut() else {
            return;
        };
        if self.frames_fed == 0 && self.in_l.is_empty() {
            return;
        }
        let expected_total = ((self.frames_fed as f64) * (self.out_rate as f64)
            / (self.in_rate as f64))
            .ceil() as u64
            + resampler.output_delay() as u64;

        let mut guard = 0usize;
        while self.frames_emitted < expected_total && guard < 16 {
            let needed = resampler.input_frames_next();
            self.in_l.resize(needed, 0.0);
            self.in_r.resize(needed, 0.0);
            let waves_in = [&self.in_l[..needed], &self.in_r[..needed]];
            if let Ok((_used, produced)) =
                resampler.process_into_buffer(&waves_in, &mut self.out_buf, None)
            {
                let remaining = (expected_total - self.frames_emitted) as usize;
                let emit = produced.min(remaining);
                out.reserve(emit * 2);
                for i in 0..emit {
                    out.push(self.out_buf[0][i]);
                    out.push(self.out_buf[1][i]);
                }
                self.frames_emitted += emit as u64;
                if produced == 0 {
                    break;
                }
            } else {
                break;
            }
            self.in_l.clear();
            self.in_r.clear();
            guard += 1;
        }
        self.in_l.clear();
        self.in_r.clear();
        self.frames_fed = 0;
        self.frames_emitted = 0;
        resampler.reset();
    }

    pub fn rates(&self) -> (u32, u32) {
        (self.in_rate, self.out_rate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    #[test]
    fn downsampling_96k_to_48k_attenuates_ultrasonic_aliasing() {
        let mut rs = StereoResampler::new(96_000, 48_000);
        assert!(!rs.is_passthrough());
        // Feed a pure 35 kHz ultrasonic tone (above 48 kHz Nyquist = 24 kHz)
        let frames = 4096usize;
        let mut input = vec![0.0_f32; frames * 2];
        for i in 0..frames {
            let s = (2.0 * PI * 35_000.0 * i as f64 / 96_000.0).sin() as f32 * 0.8;
            input[i * 2] = s;
            input[i * 2 + 1] = s;
        }
        let mut output = Vec::new();
        rs.process(&input, &mut output);
        assert!(output.len() > 1000);
        // Steady-state middle region must be strongly attenuated (no aliasing foldback)
        let mid = &output[output.len() / 2..];
        let peak = mid.iter().map(|v| v.abs()).fold(0.0_f32, f32::max);
        assert!(peak < 0.01, "expected ultrasonic attenuation, got peak={}", peak);
    }

    #[test]
    fn flush_drains_internal_fft_delay_even_on_exact_chunk_boundary() {
        let mut rs = StereoResampler::new(44_100, 48_000);
        let frames = 4096usize;
        let mut input = vec![0.0_f32; frames * 2];
        input[(frames - 8) * 2] = 0.9;
        input[(frames - 8) * 2 + 1] = 0.9;
        let mut out = Vec::new();
        rs.process(&input, &mut out);
        let pre_flush_len = out.len();
        rs.flush(&mut out);
        assert!(out.len() > pre_flush_len);
        let tail_peak = out[pre_flush_len..]
            .iter()
            .map(|v| v.abs())
            .fold(0.0_f32, f32::max);
        assert!(tail_peak > 0.2, "tail impulse lost: {tail_peak}");
    }
}
