//! The FDSelect of a CID-keyed or CFF2 face.
//! Translated from FreeType 2.15.0 (see `docs/provenance.md`).

use super::Version;
use crate::read::{u16_at, u32_at};
use triergon_core::{Error, Result};

#[derive(Clone, Copy, Debug)]
enum FdSelectFormat {
    /// Format 0.
    PerGlyph,
    /// Format 3.
    Ranges,
    /// Format 4, of CFF2.
    WideRanges,
}

/// Which Font DICT each glyph uses (TN 5176 section 19; CFF2 `FDSelect`).
#[derive(Clone, Copy, Debug)]
pub(super) struct FdSelect {
    offset: usize,
    format: FdSelectFormat,
}

impl FdSelect {
    /// Checks the header at `offset`; entries are read per glyph.
    pub(super) fn read(
        table: &[u8],
        offset: usize,
        glyph_count: u16,
        version: Version,
    ) -> Result<Self> {
        let format = *table
            .get(offset)
            .ok_or(Error::Invalid("CFF FDSelect outside the table"))?;
        let (format, needed) = match format {
            0 => (FdSelectFormat::PerGlyph, Some(1 + usize::from(glyph_count))),
            3 => (
                FdSelectFormat::Ranges,
                u16_at(table, offset + 1).map(|n| 5 + 3 * usize::from(n)),
            ),
            4 if version == Version::Cff2 => (
                FdSelectFormat::WideRanges,
                u32_at(table, offset + 1)
                    .and_then(|n| usize::try_from(n).ok()?.checked_mul(6)?.checked_add(9)),
            ),
            _ => return Err(Error::Invalid("CFF FDSelect format")),
        };
        if needed.is_none_or(|n| offset.checked_add(n).is_none_or(|end| end > table.len())) {
            return Err(Error::Invalid("CFF FDSelect outside the table"));
        }
        Ok(Self { offset, format })
    }

    /// The index of `glyph`'s Font DICT.
    pub(super) fn font_dict(self, table: &[u8], glyph: u32) -> Option<usize> {
        let at = self.offset + 1;
        match self.format {
            FdSelectFormat::PerGlyph => table
                .get(at + usize::try_from(glyph).ok()?)
                .map(|&fd| usize::from(fd)),
            FdSelectFormat::Ranges => fd_ranges::<false>(table, at, glyph),
            FdSelectFormat::WideRanges => fd_ranges::<true>(table, at, glyph),
        }
    }
}

fn fd_ranges<const WIDE: bool>(table: &[u8], at: usize, glyph: u32) -> Option<usize> {
    let read = |at| {
        if WIDE {
            u32_at(table, at)
        } else {
            u16_at(table, at).map(u32::from)
        }
    };
    let field = if WIDE { 4 } else { 2 };
    let width = if WIDE { 6 } else { 3 };
    let mut low = 0;
    let mut high = usize::try_from(read(at)?).ok()?;
    while low < high {
        let mid = low + (high - low) / 2;
        let range = at + field + width * mid;
        let first = read(range)?;
        let next = read(range + width)?;
        if glyph < first {
            high = mid;
        } else if glyph >= next {
            low = mid + 1;
        } else {
            return if WIDE {
                u16_at(table, range + field).map(usize::from)
            } else {
                table.get(range + field).copied().map(usize::from)
            };
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{FdSelect, Version};

    #[test]
    fn a_glyph_finds_the_font_dict_of_its_range_or_entry() {
        let found = |table: &[u8], glyphs, version| -> Vec<_> {
            let select = FdSelect::read(table, 0, glyphs, version).unwrap();
            (0..=u32::from(glyphs))
                .map(|glyph| select.font_dict(table, glyph))
                .collect()
        };
        // Format 3: glyphs 0-1 use FD 2, glyphs 2-4 FD 0; sentinel 5.
        assert_eq!(
            found(&[3, 0, 2, 0, 0, 2, 0, 2, 0, 0, 5], 5, Version::Cff1),
            [Some(2), Some(2), Some(0), Some(0), Some(0), None]
        );
        // Format 4: glyph 0 uses FD 258, glyph 1 FD 3; sentinel 2.
        let wide = [
            4, 0, 0, 0, 2, 0, 0, 0, 0, 1, 2, 0, 0, 0, 1, 0, 3, 0, 0, 0, 2,
        ];
        assert_eq!(found(&wide, 2, Version::Cff2), [Some(258), Some(3), None]);
        assert_eq!(
            found(&[0, 1, 0], 2, Version::Cff1),
            [Some(1), Some(0), None]
        );
    }

    #[test]
    fn a_header_that_does_not_fit_the_table_or_the_version_is_refused() {
        let read = |table: &[u8], version| FdSelect::read(table, 0, 3, version).is_ok();
        assert!(!read(&[], Version::Cff1));
        assert!(!read(&[0, 1, 0], Version::Cff1));
        assert!(!read(&[3, 0, 1, 0, 0, 2, 0], Version::Cff1));
        let wide = [4, 0, 0, 0, 0, 0, 0, 0, 3];
        assert!(read(&wide, Version::Cff2) && !read(&wide, Version::Cff1));
    }
}
