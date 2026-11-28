/// LSB-first bit packing (Vorbis I section 2).
#[derive(Default)]
pub(super) struct Bits {
    pub(super) bytes: Vec<u8>,
    at: usize,
}

impl Bits {
    pub(super) fn put(&mut self, value: u64, width: u32) -> &mut Self {
        for bit in 0..width {
            if self.at.is_multiple_of(8) {
                self.bytes.push(0);
            }
            if value >> bit & 1 != 0 {
                *self.bytes.last_mut().unwrap() |= 1 << (self.at % 8);
            }
            self.at += 1;
        }
        self
    }
}
