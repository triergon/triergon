//! The size and type fields of a tx3g box.

#[derive(Clone, Copy, Debug)]
pub(super) struct Header {
    pub(super) short_size: u32,
    pub(super) kind: [u8; 4],
}

impl Header {
    pub(super) fn buffered(bytes: [u8; 16]) -> (Self, [u8; 8]) {
        let [a, b, c, d, kind @ .., e, f, g, h, i, j, k, l] = bytes;
        let header = Self {
            short_size: u32::from_be_bytes([a, b, c, d]),
            kind,
        };
        (header, [e, f, g, h, i, j, k, l])
    }

    /// The declared size, before the reader decides how to treat zero.
    pub(super) fn size(self, extension: [u8; 8]) -> u64 {
        if self.short_size == 1 {
            u64::from_be_bytes(extension)
        } else {
            u64::from(self.short_size)
        }
    }
}
