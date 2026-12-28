//! Bit writers for tests that author streams field by field.

/// Writes fields most significant bit first into bytes.
#[derive(Clone, Debug, Default)]
pub struct BitWriter {
    bytes: Vec<u8>,
    /// Bits used in the last byte; zero when it is full or there is none.
    used: u32,
}

impl BitWriter {
    /// Appends the low `width` bits of `value`, at most 64.
    pub fn put(&mut self, value: u64, width: u32) -> &mut Self {
        for bit in (0..width).rev() {
            if self.used == 0 {
                self.bytes.push(0);
            }
            if let Some(last) = self.bytes.last_mut() {
                *last |= ((value >> bit) & 1) as u8 * (0x80 >> self.used);
            }
            self.used = (self.used + 1) % 8;
        }
        self
    }

    /// Appends one bit.
    pub fn flag(&mut self, set: bool) -> &mut Self {
        self.put(u64::from(set), 1)
    }

    /// Appends `value` as an unsigned Exp-Golomb code, ue(v).
    pub fn ue(&mut self, value: u32) -> &mut Self {
        let code = u64::from(value) + 1;
        let width = 64 - code.leading_zeros();
        self.put(0, width - 1).put(code, width)
    }

    /// Appends `value` as a signed Exp-Golomb code, se(v).
    pub fn se(&mut self, value: i32) -> &mut Self {
        let magnitude = value.unsigned_abs();
        self.ue(if value > 0 {
            2 * magnitude - 1
        } else {
            2 * magnitude
        })
    }

    /// Appends zero bits up to the next byte boundary.
    pub fn align(&mut self) -> &mut Self {
        self.used = 0;
        self
    }

    /// The number of bits written.
    pub fn bit_len(&self) -> usize {
        self.bytes.len() * 8 - (8 - self.used as usize) % 8
    }

    /// The bytes so far, the last one padded with zero bits.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The bytes, the last one padded with zero bits.
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// The bits as a NAL unit after `header`: the RBSP stop bit, zero bits to the
    /// byte boundary, and an emulation prevention byte before each byte of at
    /// most 3 that follows two zero bytes.
    pub fn nal(&self, header: &[u8]) -> Vec<u8> {
        let mut rbsp = self.clone();
        rbsp.flag(true);
        let mut nal = header.to_vec();
        let mut zeros = 0;
        for byte in rbsp.bytes {
            if zeros == 2 && byte <= 3 {
                nal.push(3);
                zeros = 0;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            nal.push(byte);
        }
        nal
    }
}

/// Writes fields least significant bit first into bytes, as Vorbis and DEFLATE
/// pack them.
#[derive(Clone, Debug, Default)]
pub struct LsbBitWriter {
    bytes: Vec<u8>,
    used: u32,
}

impl LsbBitWriter {
    /// Appends the low `width` bits of `value`, lowest first, at most 64.
    pub fn put(&mut self, value: u64, width: u32) -> &mut Self {
        for bit in 0..width {
            if self.used == 0 {
                self.bytes.push(0);
            }
            if let Some(last) = self.bytes.last_mut() {
                *last |= (((value >> bit) & 1) as u8) << self.used;
            }
            self.used = (self.used + 1) % 8;
        }
        self
    }

    /// The bytes, the last one padded with zero bits.
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_fill_bytes_from_the_top_and_pad_with_zeros() {
        let mut bits = BitWriter::default();
        bits.put(0b101, 3).flag(true).put(0x1ff, 9);
        assert_eq!(bits.bit_len(), 13);
        assert_eq!(bits.bytes(), [0b1011_1111, 0b1111_1000]);
        bits.align().put(0xa5, 8);
        assert_eq!(bits.bit_len(), 24);
        assert_eq!(bits.into_bytes(), [0xbf, 0xf8, 0xa5]);
    }

    #[test]
    fn exp_golomb_codes_follow_the_h264_tables() {
        let code = |write: &dyn Fn(&mut BitWriter) -> &mut BitWriter| {
            let mut bits = BitWriter::default();
            write(&mut bits);
            (bits.bit_len(), bits.into_bytes())
        };
        assert_eq!(code(&|b| b.ue(0)), (1, vec![0x80]));
        assert_eq!(code(&|b| b.ue(3)), (5, vec![0b0010_0000]));
        assert_eq!(code(&|b| b.se(1)), (3, vec![0b0100_0000]));
        assert_eq!(code(&|b| b.se(-1)), (3, vec![0b0110_0000]));
        assert_eq!(code(&|b| b.ue(u32::MAX)).0, 65);
    }

    #[test]
    fn a_nal_unit_gets_its_stop_bit_and_emulation_prevention() {
        let mut bits = BitWriter::default();
        bits.put(0, 16).put(1, 8).put(0, 15);
        assert_eq!(bits.nal(&[0x67]), [0x67, 0, 0, 3, 1, 0, 1]);
        assert_eq!(BitWriter::default().nal(&[]), [0x80]);
    }

    #[test]
    fn lsb_fields_fill_bytes_from_the_bottom() {
        let mut bits = LsbBitWriter::default();
        bits.put(0b101, 3).put(0x1ff, 9);
        assert_eq!(bits.into_bytes(), [0b1111_1101, 0b0000_1111]);
    }
}
