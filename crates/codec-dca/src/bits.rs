//! Big-endian bit reader over a normalized (16-bit big-endian word order) DTS bitstream.
//!
//! Reads past the end of the buffer return zero bits; callers check `overrun()` at
//! structural checkpoints so that a truncated frame is reported as a typed error rather
//! than a panic.
//!
use core::ops::{Deref, DerefMut};
use triergon_bitstream::CachedBitReader;

use crate::tables::HuffBook;

pub(crate) struct BitReader<'a>(CachedBitReader<'a>);

impl<'a> Deref for BitReader<'a> {
    type Target = CachedBitReader<'a>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for BitReader<'_> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<'a> BitReader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self(CachedBitReader::new(data))
    }

    /// Decode one symbol from a two-level Huffman lookup table.
    #[inline]
    pub(crate) fn huff(&mut self, book: &HuffBook) -> i32 {
        let w = self.peek32();
        let pb = book.primary_bits;
        let (sym, len) = book.lut[(w >> (32 - pb)) as usize];
        if len > 0 {
            self.skip(len as usize);
            return i32::from(sym);
        }
        let sb = (-len) as u32;
        let idx = ((w << pb) >> (32 - sb)) as usize + sym as usize;
        let (sym2, len2) = book.lut[idx];
        self.skip(len2 as usize);
        i32::from(sym2)
    }
}
