//! Pure-Rust reader for stereo DSF (.dsf) and DSDIFF (.dff) streams.
//! Supports DSD64 (2.8224 / 3.072 MHz), DSD128, DSD256, DSD512.
//!
//! Can emit either:
//! - Planar MSB-first raw DSD bytes (for ASIO Native DSD or DsdToPcm software decimation)
//! - 32-bit LE DoP stereo frames (for WASAPI Exclusive / ASIO DoP pass-through)

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use thiserror::Error;

const BIT_REVERSE: [u8; 256] = {
    let mut tbl = [0u8; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut r = 0u8;
        let mut b = 0u8;
        while b < 8 {
            r = (r << 1) | (((i as u8) >> b) & 1);
            b += 1;
        }
        tbl[i] = r;
        i += 1;
    }
    tbl
};

#[derive(Debug, Error)]
pub enum DsdError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Invalid or unsupported DSD container: {0}")]
    InvalidFormat(String),
}

#[derive(Debug, Clone, Copy)]
pub struct DsdInfo {
    pub is_dsf: bool,
    pub lsb_first: bool,
    pub dsd_sample_rate: u32,
    pub dop_sample_rate: u32,
    pub channels: u16,
    pub duration_ms: u64,
    pub data_offset: u64,
    pub data_bytes: u64,
    pub block_size_per_channel: usize,
}

pub struct DsdReader {
    file: File,
    info: DsdInfo,
    block_buf: Vec<u8>,
    block_pos: usize,    // in per-channel bytes
    block_avail: usize,  // in per-channel bytes
    bytes_consumed: u64, // raw file bytes consumed from data chunk
    marker_toggle: u8,   // 0 => 0x05, 1 => 0xFA
    left_scratch: Vec<u8>,
    right_scratch: Vec<u8>,
}

impl DsdReader {
    pub fn is_dsd_path(path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("dsf") || e.eq_ignore_ascii_case("dff"))
            .unwrap_or(false)
    }

    pub fn open(path: &Path) -> Result<Self, DsdError> {
        let mut file = File::open(path)?;
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let info = match ext.as_str() {
            "dsf" => parse_dsf(&mut file)?,
            "dff" => parse_dff(&mut file)?,
            _ => {
                return Err(DsdError::InvalidFormat(format!(
                    "unsupported extension: {}",
                    ext
                )))
            }
        };
        file.seek(SeekFrom::Start(info.data_offset))?;
        let buf_len = if info.is_dsf {
            (info.block_size_per_channel * info.channels as usize).max(8192)
        } else {
            8192 * info.channels as usize
        };
        Ok(Self {
            file,
            info,
            block_buf: vec![0u8; buf_len],
            block_pos: 0,
            block_avail: 0,
            bytes_consumed: 0,
            marker_toggle: 0,
            left_scratch: Vec::with_capacity(8192),
            right_scratch: Vec::with_capacity(8192),
        })
    }

    pub fn info(&self) -> DsdInfo {
        self.info
    }

    pub fn seek_ms(&mut self, ms: u64) -> Result<(), DsdError> {
        let dsd_bits = (ms as u128 * self.info.dsd_sample_rate as u128) / 1000;
        let per_ch_bytes = (dsd_bits / 8) as u64;
        // Align to 2-byte DoP boundary
        let per_ch_aligned = per_ch_bytes & !1;
        let target_bytes = if self.info.is_dsf {
            let bsz = self.info.block_size_per_channel as u64;
            let block_idx = per_ch_aligned / bsz;
            block_idx
                .saturating_mul(bsz)
                .saturating_mul(self.info.channels as u64)
        } else {
            per_ch_aligned.saturating_mul(self.info.channels as u64)
        }
        .min(self.info.data_bytes);

        let seek_pos = self
            .info
            .data_offset
            .checked_add(target_bytes)
            .ok_or_else(|| DsdError::InvalidFormat("seek offset overflow".into()))?;
        self.file.seek(SeekFrom::Start(seek_pos))?;
        self.bytes_consumed = target_bytes;
        self.block_pos = 0;
        self.block_avail = 0;
        Ok(())
    }

    /// Reads up to `max_bytes_per_ch` MSB-first DSD bytes per channel into `left` and `right`.
    /// Returns bytes written per channel (0 on EOF).
    pub fn read_planar_msb(
        &mut self,
        left: &mut Vec<u8>,
        right: &mut Vec<u8>,
        max_bytes_per_ch: usize,
    ) -> Result<usize, DsdError> {
        left.clear();
        right.clear();
        left.reserve(max_bytes_per_ch);
        right.reserve(max_bytes_per_ch);
        let mut count = 0usize;
        while count < max_bytes_per_ch {
            if self.block_pos >= self.block_avail && !self.refill_block()? {
                break;
            }
            let take = (self.block_avail - self.block_pos).min(max_bytes_per_ch - count);
            if self.info.is_dsf {
                let r_base = self.info.block_size_per_channel;
                if self.info.lsb_first {
                    for k in 0..take {
                        let idx = self.block_pos + k;
                        left.push(BIT_REVERSE[self.block_buf[idx] as usize]);
                        right.push(BIT_REVERSE[self.block_buf[r_base + idx] as usize]);
                    }
                } else {
                    for k in 0..take {
                        let idx = self.block_pos + k;
                        left.push(self.block_buf[idx]);
                        right.push(self.block_buf[r_base + idx]);
                    }
                }
            } else {
                for k in 0..take {
                    let off = (self.block_pos + k) * 2;
                    left.push(self.block_buf[off]);
                    right.push(self.block_buf[off + 1]);
                }
            }
            self.block_pos += take;
            count += take;
        }
        Ok(count)
    }

    /// Reads up to `max_dop_frames` stereo 32-bit LE DoP frames (8 bytes/stereo frame) into `out`.
    /// Reuses internal planar scratch buffers (zero hot-path allocations) and pads an odd
    /// trailing byte with DSD silence (`0x69`) instead of dropping it.
    pub fn read_dop_32le(
        &mut self,
        out: &mut Vec<u8>,
        max_dop_frames: usize,
    ) -> Result<usize, DsdError> {
        let mut left = std::mem::take(&mut self.left_scratch);
        let mut right = std::mem::take(&mut self.right_scratch);
        let res = self.read_planar_msb(&mut left, &mut right, max_dop_frames * 2);
        let got = match res {
            Ok(n) => n,
            Err(e) => {
                self.left_scratch = left;
                self.right_scratch = right;
                return Err(e);
            }
        };
        if got % 2 == 1 {
            left.push(0x69);
            right.push(0x69);
        }
        let frames = left.len() / 2;
        out.clear();
        out.reserve(frames * 8);
        for f in 0..frames {
            let marker = if self.marker_toggle == 0 { 0x05 } else { 0xFA };
            self.marker_toggle ^= 1;
            let l0 = left[f * 2];
            let l1 = left[f * 2 + 1];
            let r0 = right[f * 2];
            let r1 = right[f * 2 + 1];
            // 32-bit LE: [0x00, dsd_byte_1, dsd_byte_0, marker]
            out.extend_from_slice(&[0x00, l1, l0, marker]);
            out.extend_from_slice(&[0x00, r1, r0, marker]);
        }
        self.left_scratch = left;
        self.right_scratch = right;
        Ok(out.len())
    }

    fn refill_block(&mut self) -> Result<bool, DsdError> {
        let remaining = self.info.data_bytes.saturating_sub(self.bytes_consumed);
        if remaining == 0 {
            return Ok(false);
        }
        let ch = self.info.channels as usize;
        if self.info.is_dsf {
            let frame_bytes = self.info.block_size_per_channel * ch;
            if (remaining as usize) < frame_bytes {
                return Ok(false);
            }
            self.file.read_exact(&mut self.block_buf[..frame_bytes])?;
            self.bytes_consumed += frame_bytes as u64;
            self.block_pos = 0;
            self.block_avail = self.info.block_size_per_channel;
            Ok(true)
        } else {
            let want = (self.block_buf.len().min(remaining as usize)) & !1;
            if want == 0 {
                return Ok(false);
            }
            self.file.read_exact(&mut self.block_buf[..want])?;
            self.bytes_consumed += want as u64;
            self.block_pos = 0;
            self.block_avail = want / 2;
            Ok(true)
        }
    }
}

fn parse_dsf(file: &mut File) -> Result<DsdInfo, DsdError> {
    let file_len = file.metadata()?.len();
    if file_len < 92 {
        return Err(DsdError::InvalidFormat("DSF file too short".into()));
    }
    let mut dsd_chunk = [0u8; 28];
    file.read_exact(&mut dsd_chunk)?;
    if &dsd_chunk[0..4] != b"DSD " {
        return Err(DsdError::InvalidFormat("missing DSF magic".into()));
    }
    let dsd_size = u64::from_le_bytes(dsd_chunk[4..12].try_into().unwrap());
    if dsd_size < 28 || dsd_size.checked_add(52).is_none_or(|end| end > file_len) {
        return Err(DsdError::InvalidFormat(format!(
            "invalid DSF header size: {}",
            dsd_size
        )));
    }
    file.seek(SeekFrom::Start(dsd_size))?;

    let mut fmt_chunk = [0u8; 52];
    file.read_exact(&mut fmt_chunk)?;
    if &fmt_chunk[0..4] != b"fmt " {
        return Err(DsdError::InvalidFormat("missing DSF fmt chunk".into()));
    }
    let fmt_size = u64::from_le_bytes(fmt_chunk[4..12].try_into().unwrap());
    if fmt_size < 52 {
        return Err(DsdError::InvalidFormat(format!(
            "invalid DSF fmt size: {}",
            fmt_size
        )));
    }
    let format_id = u32::from_le_bytes(fmt_chunk[16..20].try_into().unwrap());
    let channels = u32::from_le_bytes(fmt_chunk[24..28].try_into().unwrap()) as u16;
    let sample_rate = u32::from_le_bytes(fmt_chunk[28..32].try_into().unwrap());
    let bits_per_sample = u32::from_le_bytes(fmt_chunk[32..36].try_into().unwrap());
    let mut sample_count = u64::from_le_bytes(fmt_chunk[36..44].try_into().unwrap());
    let raw_block_size = u32::from_le_bytes(fmt_chunk[44..48].try_into().unwrap()) as usize;

    let lsb_first = match bits_per_sample {
        1 => true,
        8 => false,
        other => {
            return Err(DsdError::InvalidFormat(format!(
                "unsupported DSF bits_per_sample: {}",
                other
            )));
        }
    };
    let block_size = if raw_block_size == 0 || (raw_block_size & 1) != 0 || raw_block_size > 1_048_576 {
        4096
    } else {
        raw_block_size
    };

    if format_id != 0 || channels != 2 || sample_rate < 2_822_400 {
        return Err(DsdError::InvalidFormat(format!(
            "unsupported DSF params fmt={} ch={} sr={}",
            format_id, channels, sample_rate
        )));
    }

    let data_hdr_pos = dsd_size
        .checked_add(fmt_size)
        .ok_or_else(|| DsdError::InvalidFormat("DSF data header offset overflow".into()))?;
    if data_hdr_pos.checked_add(12).is_none_or(|end| end > file_len) {
        return Err(DsdError::InvalidFormat("DSF data header out of bounds".into()));
    }
    file.seek(SeekFrom::Start(data_hdr_pos))?;
    let mut data_hdr = [0u8; 12];
    file.read_exact(&mut data_hdr)?;
    if &data_hdr[0..4] != b"data" {
        return Err(DsdError::InvalidFormat("missing DSF data chunk".into()));
    }
    let data_chunk_size = u64::from_le_bytes(data_hdr[4..12].try_into().unwrap());
    let data_offset = data_hdr_pos + 12;
    let data_bytes = data_chunk_size
        .saturating_sub(12)
        .min(file_len.saturating_sub(data_offset));
    if sample_count == 0 {
        sample_count = data_bytes.saturating_mul(8) / channels as u64;
    }
    let duration_ms = ((sample_count as u128 * 1000) / sample_rate as u128) as u64;
    Ok(DsdInfo {
        is_dsf: true,
        lsb_first,
        dsd_sample_rate: sample_rate,
        dop_sample_rate: sample_rate / 16,
        channels,
        duration_ms,
        data_offset,
        data_bytes,
        block_size_per_channel: block_size,
    })
}

fn parse_dff(file: &mut File) -> Result<DsdInfo, DsdError> {
    let file_len = file.metadata()?.len();
    if file_len < 16 {
        return Err(DsdError::InvalidFormat("DFF file too short".into()));
    }
    let mut header = [0u8; 16];
    file.read_exact(&mut header)?;
    if &header[0..4] != b"FRM8" || &header[12..16] != b"DSD " {
        return Err(DsdError::InvalidFormat("bad DFF FRM8/DSD magic".into()));
    }
    let form_size = u64::from_be_bytes(header[4..12].try_into().unwrap());
    let form_end = 12u64
        .checked_add(form_size)
        .map(|v| v.min(file_len))
        .unwrap_or(file_len);

    let mut pos = 16u64;
    let mut sample_rate = 0u32;
    let mut channels = 0u16;
    let mut data_offset = 0u64;
    let mut data_bytes = 0u64;
    let mut compression = *b"DSD ";
    let mut ch_hdr = [0u8; 12];

    while pos.checked_add(12).is_some_and(|h_end| h_end <= form_end) {
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(&mut ch_hdr)?;
        let id = &ch_hdr[0..4];
        let sz = u64::from_be_bytes(ch_hdr[4..12].try_into().unwrap());
        let body = pos + 12;
        let Some(chunk_end) = body.checked_add(sz) else {
            break;
        };
        if chunk_end > file_len {
            break;
        }
        if id == b"PROP" && sz >= 4 {
            let mut pt = [0u8; 4];
            file.read_exact(&mut pt)?;
            if &pt == b"SND " {
                let mut sp = body + 4;
                let prop_end = chunk_end;
                while sp.checked_add(12).is_some_and(|sh_end| sh_end <= prop_end) {
                    file.seek(SeekFrom::Start(sp))?;
                    file.read_exact(&mut ch_hdr)?;
                    let sid = &ch_hdr[0..4];
                    let ssz = u64::from_be_bytes(ch_hdr[4..12].try_into().unwrap());
                    let sbody = sp + 12;
                    let Some(send) = sbody.checked_add(ssz) else {
                        break;
                    };
                    if send > prop_end {
                        break;
                    }
                    if sid == b"FS  " && ssz >= 4 {
                        let mut fs = [0u8; 4];
                        file.read_exact(&mut fs)?;
                        sample_rate = u32::from_be_bytes(fs);
                    } else if sid == b"CHNL" && ssz >= 2 {
                        let mut ch = [0u8; 2];
                        file.read_exact(&mut ch)?;
                        channels = u16::from_be_bytes(ch);
                    } else if sid == b"CMPR" && ssz >= 4 {
                        file.read_exact(&mut compression)?;
                    }
                    let Some(next_sp) = send.checked_add(ssz & 1) else {
                        break;
                    };
                    if next_sp <= sp {
                        break;
                    }
                    sp = next_sp;
                }
            }
        } else if id == b"DSD " {
            data_offset = body;
            data_bytes = sz;
        }
        let Some(next_pos) = chunk_end.checked_add(sz & 1) else {
            break;
        };
        if next_pos <= pos {
            break;
        }
        pos = next_pos;
    }

    if &compression != b"DSD " {
        let comp_str = String::from_utf8_lossy(&compression);
        return Err(DsdError::InvalidFormat(format!(
            "compressed DSDIFF ('{}', e.g. DST) is not supported",
            comp_str.trim()
        )));
    }
    if channels != 2 || sample_rate < 2_822_400 || data_bytes == 0 {
        return Err(DsdError::InvalidFormat(format!(
            "unsupported DFF ch={} sr={} data={}",
            channels, sample_rate, data_bytes
        )));
    }
    let sample_count = data_bytes.saturating_mul(8) / channels as u64;
    let duration_ms = ((sample_count as u128 * 1000) / sample_rate as u128) as u64;
    Ok(DsdInfo {
        is_dsf: false,
        lsb_first: false,
        dsd_sample_rate: sample_rate,
        dop_sample_rate: sample_rate / 16,
        channels,
        duration_ms,
        data_offset,
        data_bytes,
        block_size_per_channel: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn dsf_bit_reverse_and_dop_markers() {
        let mut path = std::env::temp_dir();
        path.push("paradoxfist_test_sample.dsf");
        {
            let mut f = File::create(&path).unwrap();
            f.write_all(b"DSD ").unwrap();
            f.write_all(&28u64.to_le_bytes()).unwrap();
            f.write_all(&(28u64 + 52 + 12 + 8).to_le_bytes()).unwrap();
            f.write_all(&0u64.to_le_bytes()).unwrap();
            f.write_all(b"fmt ").unwrap();
            f.write_all(&52u64.to_le_bytes()).unwrap();
            f.write_all(&1u32.to_le_bytes()).unwrap();
            f.write_all(&0u32.to_le_bytes()).unwrap();
            f.write_all(&2u32.to_le_bytes()).unwrap();
            f.write_all(&2u32.to_le_bytes()).unwrap();
            f.write_all(&2_822_400u32.to_le_bytes()).unwrap();
            f.write_all(&1u32.to_le_bytes()).unwrap();
            f.write_all(&32u64.to_le_bytes()).unwrap();
            f.write_all(&4u32.to_le_bytes()).unwrap();
            f.write_all(&0u32.to_le_bytes()).unwrap();
            f.write_all(b"data").unwrap();
            f.write_all(&(12u64 + 8).to_le_bytes()).unwrap();
            f.write_all(&[0x80, 0x01, 0xF0, 0x0F]).unwrap();
            f.write_all(&[0x01, 0x80, 0x0F, 0xF0]).unwrap();
        }
        let mut reader = DsdReader::open(&path).unwrap();
        assert_eq!(reader.info().dsd_sample_rate, 2_822_400);
        assert_eq!(reader.info().dop_sample_rate, 176_400);
        assert_eq!(reader.info().block_size_per_channel, 4);

        let mut dop = Vec::new();
        let n = reader.read_dop_32le(&mut dop, 4).unwrap();
        assert_eq!(n, 16);
        assert_eq!(&dop[0..4], &[0x00, 0x80, 0x01, 0x05]);
        assert_eq!(dop[11], 0xFA);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn dff_overflow_chunk_size_does_not_panic() {
        let mut path = std::env::temp_dir();
        path.push("paradoxfist_test_malformed.dff");
        {
            let mut f = File::create(&path).unwrap();
            f.write_all(b"FRM8").unwrap();
            f.write_all(&u64::MAX.to_be_bytes()).unwrap();
            f.write_all(b"DSD ").unwrap();
            f.write_all(b"PROP").unwrap();
            f.write_all(&u64::MAX.to_be_bytes()).unwrap();
        }
        let err = DsdReader::open(&path);
        assert!(err.is_err());
        let _ = std::fs::remove_file(&path);
    }
}
