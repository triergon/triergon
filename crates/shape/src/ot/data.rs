//! Lenient big-endian views of OpenType layout data.
//!
//! Layout tables are read where a lookup needs them, without a separate parsing
//! pass. A read beyond the data yields zero and an offset beyond it an empty
//! view, which reads as the absent (all-zero) structure, the way HarfBuzz
//! substitutes its null objects for rejected subtables. A count is cut to the
//! records the data holds, so an array that runs past the end reads as a shorter
//! one: a rule cut off that way matches the glyphs it still lists.
//! Translated from HarfBuzz 14.6.0 (see `docs/provenance.md`).

/// A view of layout data starting at one structure.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Data<'a>(pub(crate) &'a [u8]);

impl Data<'_> {
    pub(crate) const EMPTY: Self = Self(&[]);

    pub(crate) fn u8(self, at: usize) -> u8 {
        self.0.get(at).copied().unwrap_or(0)
    }

    pub(crate) fn u16(self, at: usize) -> u16 {
        self.0
            .get(at..)
            .and_then(<[u8]>::first_chunk::<2>)
            .map_or(0, |b| u16::from_be_bytes(*b))
    }

    pub(crate) fn i16(self, at: usize) -> i16 {
        self.u16(at).cast_signed()
    }

    pub(crate) fn u24(self, at: usize) -> u32 {
        self.0
            .get(at..)
            .and_then(<[u8]>::first_chunk::<3>)
            .map_or(0, |b| u32::from_be_bytes([0, b[0], b[1], b[2]]))
    }

    pub(crate) fn u32(self, at: usize) -> u32 {
        self.0
            .get(at..)
            .and_then(<[u8]>::first_chunk::<4>)
            .map_or(0, |b| u32::from_be_bytes(*b))
    }

    /// The view at `offset` from this structure; empty when the offset is zero
    /// (null) or lies outside the data.
    pub(crate) fn at(self, offset: usize) -> Self {
        if offset == 0 {
            return Self::EMPTY;
        }
        Self(self.0.get(offset..).unwrap_or_default())
    }

    /// The structure a 16-bit offset at `at` points to.
    pub(crate) fn offset16(self, at: usize) -> Self {
        self.at(usize::from(self.u16(at)))
    }

    /// Structure `index` in the counted array of 16-bit offsets at `at`.
    pub(crate) fn indexed_offset16(self, at: usize, index: usize) -> Option<Self> {
        (index < self.count(at, at + 2, 2)).then(|| self.offset16(at + 2 + 2 * index))
    }

    /// The structure a 32-bit offset at `at` points to.
    pub(crate) fn offset32(self, at: usize) -> Self {
        self.at(self.u32(at) as usize)
    }

    pub(crate) const fn is_empty(self) -> bool {
        self.0.is_empty()
    }

    /// The number of `size`-byte records a count at `at` declares, cut to the
    /// records that start at `first` and fit in the data. Records of no bytes
    /// always fit.
    pub(crate) fn count(self, at: usize, first: usize, size: usize) -> usize {
        let declared = usize::from(self.u16(at));
        self.room(first, size)
            .map_or(declared, |room| declared.min(room))
    }

    /// [`Self::count`] for a count that includes a first record held elsewhere
    /// (the first glyph of a ligature or an input sequence), so that only the
    /// records after it are stored from `first`.
    pub(crate) fn headless_count(self, at: usize, first: usize, size: usize) -> usize {
        let declared = usize::from(self.u16(at));
        match self.room(first, size) {
            Some(room) if declared > 0 => declared.min(room + 1),
            _ => declared,
        }
    }

    /// How many `size`-byte records fit from `first` on; `None` for empty records.
    fn room(self, first: usize, size: usize) -> Option<usize> {
        self.0.len().saturating_sub(first).checked_div(size)
    }
}

#[cfg(test)]
mod tests {
    use super::Data;

    #[test]
    fn reads_past_the_end_are_zero() {
        let d = Data(&[0x12, 0x34, 0x56]);
        assert_eq!(d.u16(0), 0x1234);
        assert_eq!(d.u16(2), 0);
        assert_eq!(d.u24(0), 0x123456);
        assert_eq!(d.u32(0), 0);
        assert!(d.at(9).is_empty());
        assert!(d.offset16(0).is_empty());
        assert_eq!(Data(&[0, 9, 1, 2]).count(0, 2, 2), 1);
        assert_eq!(Data(&[0, 9]).count(0, 2, 0), 9, "empty records always fit");
        assert_eq!(Data(&[0, 9, 1, 2]).headless_count(0, 2, 2), 2);
        assert_eq!(Data(&[0, 0, 1, 2]).headless_count(0, 2, 2), 0);
    }
}
