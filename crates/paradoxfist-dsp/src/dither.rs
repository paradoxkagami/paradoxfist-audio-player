//! High-precision f32 -> PCM integer packing with optional TPDF dither.

pub struct TpdfDither {
    rng_state: u64,
}

impl Default for TpdfDither {
    fn default() -> Self {
        Self::new()
    }
}

impl TpdfDither {
    pub fn new() -> Self {
        Self {
            rng_state: 0x9E37_79B9_7F4A_7C15,
        }
    }

    #[inline]
    fn next_u32(&mut self) -> u32 {
        // xorshift64*
        let mut x = self.rng_state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng_state = x;
        ((x.wrapping_mul(0x2545_F491_4F6C_DD1D)) >> 32) as u32
    }

    /// Triangular PDF noise in [-1.0, +1.0] LSB.
    #[inline]
    fn next_tpdf(&mut self) -> f32 {
        let a = (self.next_u32() as f32) * (1.0 / 4294967296.0);
        let b = (self.next_u32() as f32) * (1.0 / 4294967296.0);
        a - b
    }

    /// Quantizes a single normalized `f32` sample to 16-bit signed PCM with TPDF dither.
    #[inline]
    pub fn quantize_i16(&mut self, s: f32) -> i16 {
        let scaled = s.clamp(-1.0, 1.0) * 32767.0 + self.next_tpdf();
        scaled.round().clamp(-32768.0, 32767.0) as i16
    }

    pub fn f32_to_i16_le(&mut self, src: &[f32], dst: &mut Vec<u8>) {
        dst.clear();
        dst.reserve(src.len() * 2);
        for &s in src {
            let q = self.quantize_i16(s);
            dst.extend_from_slice(&q.to_le_bytes());
        }
    }

    pub fn f32_to_i24_packed_le(&mut self, src: &[f32], dst: &mut Vec<u8>) {
        dst.clear();
        dst.reserve(src.len() * 3);
        for &s in src {
            let q = (s.clamp(-1.0, 1.0) * 8_388_607.0)
                .round()
                .clamp(-8_388_608.0, 8_388_607.0) as i32;
            dst.push((q & 0xFF) as u8);
            dst.push(((q >> 8) & 0xFF) as u8);
            dst.push(((q >> 16) & 0xFF) as u8);
        }
    }

    pub fn f32_to_i32_le(&mut self, src: &[f32], dst: &mut Vec<u8>) {
        dst.clear();
        dst.reserve(src.len() * 4);
        for &s in src {
            let q = ((s.clamp(-1.0, 1.0) as f64) * 2_147_483_647.0)
                .round()
                .clamp(-2_147_483_648.0, 2_147_483_647.0) as i32;
            dst.extend_from_slice(&q.to_le_bytes());
        }
    }
}
