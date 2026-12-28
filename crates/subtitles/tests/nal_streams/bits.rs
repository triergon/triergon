/// RBSP bits, most significant first.
#[derive(Default)]
pub(crate) struct Bits(pub(super) Vec<bool>);

impl Bits {
    pub(crate) fn u(&mut self, value: u64, width: u32) -> &mut Self {
        self.0
            .extend((0..width).rev().map(|bit| value >> bit & 1 == 1));
        self
    }

    pub(crate) fn flag(&mut self, set: bool) -> &mut Self {
        self.u(u64::from(set), 1)
    }

    pub(crate) fn ue(&mut self, value: u32) -> &mut Self {
        let code = u64::from(value) + 1;
        let width = 64 - code.leading_zeros();
        self.u(0, width - 1).u(code, width)
    }

    pub(crate) fn se(&mut self, value: i32) -> &mut Self {
        let code = if value > 0 {
            2 * value.unsigned_abs() - 1
        } else {
            2 * value.unsigned_abs()
        };
        self.ue(code)
    }

    /// The NAL unit: `header`, the bits with their stop bit, and emulation
    /// prevention bytes.
    pub(crate) fn nal(&mut self, header: &[u8]) -> Vec<u8> {
        self.flag(true);
        while !self.0.len().is_multiple_of(8) {
            self.flag(false);
        }
        let mut nal = header.to_vec();
        let mut zeros = 0;
        for byte in self.0.chunks(8) {
            let byte = byte.iter().fold(0u8, |b, &bit| b << 1 | u8::from(bit));
            if zeros >= 2 && byte <= 3 {
                nal.push(3);
                zeros = 0;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            nal.push(byte);
        }
        nal
    }
}
