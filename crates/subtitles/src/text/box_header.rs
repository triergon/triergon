//! The size and type fields of a tx3g box.

use triergon_core::{Error, Result};

#[derive(Clone, Copy, Debug)]
pub(super) struct Header {
    pub(super) short_size: u32,
    pub(super) kind: [u8; 4],
}

impl Header {
    /// The bytes the size and type fields of a box take, `size` being its
    /// first four: a size of 1 is followed, after the type, by a 64-bit one.
    pub(super) fn length(size: [u8; 4]) -> usize {
        if size == [0, 0, 0, 1] { 16 } else { 8 }
    }

    pub(super) fn buffered(bytes: [u8; 16]) -> (Self, [u8; 8]) {
        let [a, b, c, d, kind @ .., e, f, g, h, i, j, k, l] = bytes;
        let header = Self {
            short_size: u32::from_be_bytes([a, b, c, d]),
            kind,
        };
        (header, [e, f, g, h, i, j, k, l])
    }

    /// The end of the box that starts at `start`, whose header takes `length`
    /// bytes, in an input of `total` bytes that holds the header. A size of 0
    /// ends the box with the input. `Error::Invalid` for a size below
    /// `length`; `Error::Truncated` for one the input does not hold.
    pub(super) fn end(
        self,
        extension: [u8; 8],
        start: usize,
        length: usize,
        total: usize,
    ) -> Result<usize> {
        let left = (total - start) as u64;
        let size = match self.short_size {
            0 => left,
            1 => u64::from_be_bytes(extension),
            size => u64::from(size),
        };
        if size < length as u64 {
            return Err(Error::Invalid("tx3g box smaller than its header"));
        }
        // Compared before it is narrowed: a 64-bit size may exceed `usize`.
        if size > left {
            return Err(Error::Truncated);
        }
        Ok(start + size as usize)
    }
}
