//! Universal PCM decoder backed by Symphonia (FLAC, WAV, ALAC, MP3, AAC, Ogg, AIFF).

use std::fs::File;
use std::path::Path;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{
    CodecType, Decoder, DecoderOptions, CODEC_TYPE_ALAC, CODEC_TYPE_FLAC, CODEC_TYPE_NULL,
    CODEC_TYPE_PCM_ALAW, CODEC_TYPE_PCM_F32BE, CODEC_TYPE_PCM_F32LE, CODEC_TYPE_PCM_F64BE,
    CODEC_TYPE_PCM_F64LE, CODEC_TYPE_PCM_MULAW, CODEC_TYPE_PCM_S16BE, CODEC_TYPE_PCM_S16BE_PLANAR,
    CODEC_TYPE_PCM_S16LE, CODEC_TYPE_PCM_S16LE_PLANAR, CODEC_TYPE_PCM_S24BE,
    CODEC_TYPE_PCM_S24LE, CODEC_TYPE_PCM_S32BE, CODEC_TYPE_PCM_S32BE_PLANAR,
    CODEC_TYPE_PCM_S32LE, CODEC_TYPE_PCM_S32LE_PLANAR, CODEC_TYPE_PCM_S8,
    CODEC_TYPE_PCM_S8_PLANAR, CODEC_TYPE_PCM_U16BE, CODEC_TYPE_PCM_U16LE, CODEC_TYPE_PCM_U24BE,
    CODEC_TYPE_PCM_U24LE, CODEC_TYPE_PCM_U32BE, CODEC_TYPE_PCM_U32LE, CODEC_TYPE_PCM_U8,
    CODEC_TYPE_PCM_U8_PLANAR,
};
use symphonia::core::errors::Error as SymphError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PcmError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Symphonia error: {0}")]
    Symphonia(#[from] SymphError),
    #[error("No playable audio track found")]
    NoAudioTrack,
}

#[derive(Debug, Clone)]
pub struct PcmInfo {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub duration_ms: u64,
    pub codec_name: String,
    pub is_lossy: bool,
}

fn is_lossless_codec(codec: CodecType) -> bool {
    matches!(
        codec,
        CODEC_TYPE_FLAC
            | CODEC_TYPE_ALAC
            | CODEC_TYPE_PCM_S32LE
            | CODEC_TYPE_PCM_S32BE
            | CODEC_TYPE_PCM_S24LE
            | CODEC_TYPE_PCM_S24BE
            | CODEC_TYPE_PCM_S16LE
            | CODEC_TYPE_PCM_S16BE
            | CODEC_TYPE_PCM_S8
            | CODEC_TYPE_PCM_U32LE
            | CODEC_TYPE_PCM_U32BE
            | CODEC_TYPE_PCM_U24LE
            | CODEC_TYPE_PCM_U24BE
            | CODEC_TYPE_PCM_U16LE
            | CODEC_TYPE_PCM_U16BE
            | CODEC_TYPE_PCM_U8
            | CODEC_TYPE_PCM_F32LE
            | CODEC_TYPE_PCM_F32BE
            | CODEC_TYPE_PCM_F64LE
            | CODEC_TYPE_PCM_F64BE
            | CODEC_TYPE_PCM_S32LE_PLANAR
            | CODEC_TYPE_PCM_S32BE_PLANAR
            | CODEC_TYPE_PCM_S16LE_PLANAR
            | CODEC_TYPE_PCM_S16BE_PLANAR
            | CODEC_TYPE_PCM_S8_PLANAR
            | CODEC_TYPE_PCM_U8_PLANAR
            | CODEC_TYPE_PCM_MULAW
            | CODEC_TYPE_PCM_ALAW
    )
}

pub struct PcmDecoder {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    info: PcmInfo,
    sample_buf: Option<SampleBuffer<f32>>,
}

impl PcmDecoder {
    pub fn open(path: &Path) -> Result<Self, PcmError> {
        let file = File::open(path)?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let probed = symphonia::default::get_probe().format(
            &hint,
            mss,
            &FormatOptions {
                enable_gapless: true,
                ..Default::default()
            },
            &MetadataOptions::default(),
        )?;
        let format = probed.format;
        let track = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .ok_or(PcmError::NoAudioTrack)?;

        let track_id = track.id;
        let params = &track.codec_params;
        let sample_rate = params.sample_rate.unwrap_or(44100);
        let channels = params
            .channels
            .map(|c| c.count() as u16)
            .unwrap_or(2);
        let bits_per_sample = params
            .bits_per_sample
            .or(params.bits_per_coded_sample)
            .unwrap_or(16) as u16;
        let duration_ms = match (params.n_frames, params.sample_rate) {
            (Some(frames), Some(sr)) if sr > 0 => (frames * 1000) / sr as u64,
            _ => 0,
        };
        let codec_name = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("PCM")
            .to_ascii_uppercase();

        let is_lossy = !is_lossless_codec(params.codec);

        let decoder = symphonia::default::get_codecs()
            .make(params, &DecoderOptions::default())?;

        Ok(Self {
            format,
            decoder,
            track_id,
            info: PcmInfo {
                sample_rate,
                channels,
                bits_per_sample,
                duration_ms,
                codec_name,
                is_lossy,
            },
            sample_buf: None,
        })
    }

    pub fn info(&self) -> &PcmInfo {
        &self.info
    }

    pub fn seek_ms(&mut self, ms: u64) -> Result<(), PcmError> {
        let secs = ms / 1000;
        let frac = (ms % 1000) as f64 / 1000.0;
        self.format.seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time: Time::new(secs, frac),
                track_id: Some(self.track_id),
            },
        )?;
        self.decoder.reset();
        Ok(())
    }

    /// Decodes the next packet into interleaved stereo `f32` appended to `out`.
    /// Returns `Ok(false)` on natural EOF.
    pub fn next_stereo_f32(&mut self, out: &mut Vec<f32>) -> Result<bool, PcmError> {
        out.clear();
        loop {
            let packet = match self.format.next_packet() {
                Ok(p) => p,
                Err(SymphError::IoError(e))
                    if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    return Ok(false);
                }
                Err(SymphError::ResetRequired) => {
                    self.decoder.reset();
                    if let Some(track) = self.format.tracks().iter().find(|t| t.id == self.track_id)
                    {
                        if let Some(sr) = track.codec_params.sample_rate {
                            self.info.sample_rate = sr;
                        }
                        if let Some(ch) = track.codec_params.channels {
                            self.info.channels = ch.count() as u16;
                        }
                    }
                    continue;
                }
                Err(e) => return Err(PcmError::Symphonia(e)),
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            match self.decoder.decode(&packet) {
                Ok(decoded) => {
                    let spec = *decoded.spec();
                    let ch = spec.channels.count().max(1);
                    let frames = decoded.frames();
                    if frames == 0 {
                        continue;
                    }
                    let buf = self.sample_buf.get_or_insert_with(|| {
                        SampleBuffer::<f32>::new(decoded.capacity() as u64, spec)
                    });
                    if buf.capacity() < frames * ch {
                        *buf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
                    }
                    buf.copy_interleaved_ref(decoded);
                    let samples = buf.samples();
                    out.reserve(frames * 2);
                    if ch == 2 {
                        out.extend_from_slice(samples);
                    } else if ch == 1 {
                        for &s in samples {
                            out.push(s);
                            out.push(s);
                        }
                    } else {
                        // ITU-R BS.775 stereo downmix for multichannel PCM (e.g. 5.1 / 7.1)
                        let c_gain = std::f32::consts::FRAC_1_SQRT_2;
                        let s_gain = std::f32::consts::FRAC_1_SQRT_2;
                        for frame in samples.chunks_exact(ch) {
                            let mut l = frame[0];
                            let mut r = frame[1];
                            let mut norm = 1.0_f32;
                            if ch >= 3 {
                                // Center (idx 2)
                                l += frame[2] * c_gain;
                                r += frame[2] * c_gain;
                                norm += c_gain;
                            }
                            if ch >= 6 {
                                // Surround L/R (idx 4, 5; skip LFE at idx 3)
                                l += frame[4] * s_gain;
                                r += frame[5] * s_gain;
                                norm += s_gain;
                            }
                            if ch >= 8 {
                                // Back surround L/R (idx 6, 7)
                                l += frame[6] * s_gain;
                                r += frame[7] * s_gain;
                                norm += s_gain;
                            }
                            out.push(l / norm);
                            out.push(r / norm);
                        }
                    }
                    return Ok(true);
                }
                Err(SymphError::DecodeError(_)) => continue,
                Err(e) => return Err(PcmError::Symphonia(e)),
            }
        }
    }
}
