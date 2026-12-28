//! Formats 14 and 15: Unicode variation sequences.

use super::Visits;
use crate::GlyphId;
use crate::read::{bsearch, u16_at, u24_at, u32_at};

/// How a Unicode variation sequence maps, in a `cmap` format 14 or 15 subtable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Variant {
    /// To the base character's glyph in the face's Unicode charmap.
    Default,
    /// To this glyph.
    Glyph(GlyphId),
    /// Not at all.
    None,
}

/// A `cmap` variation-sequence subtable: format 14, or the format 15 variant
/// whose mappings name three-byte glyphs.
/// [`Font::variation_sequences`](crate::Font::variation_sequences) gives the
/// face's; [`Self::format14`] reads one another reader selects.
#[derive(Clone, Copy, Debug)]
pub struct VariationSequences<'f> {
    table: &'f [u8],
    extended: bool,
}

impl<'f> VariationSequences<'f> {
    pub(crate) const fn new(table: &'f [u8], extended: bool) -> Self {
        Self { table, extended }
    }

    /// The sequences of the format 14 subtable starting `table`, read to the
    /// end of the `cmap` table, for a reader that selects the subtable by
    /// its own rule.
    pub const fn format14(table: &'f [u8]) -> Self {
        Self::new(table, false)
    }

    /// How `c` followed by `selector` maps: the selector's record, then its
    /// default ranges, then its mappings, where glyph 0 is none, each found
    /// by binary search ([`bsearch`], whose result on the ascending tables
    /// validation keeps does not depend on the probes). An offset of zero is
    /// no table, as is one whose entries run past the end of the `cmap`
    /// table, and a glyph beyond 65535 is none. FreeType 2.15.0 and HarfBuzz
    /// 14.6.0 both read a subtable they keep this way.
    pub fn variant(&self, c: u32, selector: u32) -> Variant {
        let table = self.table;
        let u24 = |t: &[u8], at: usize| u24_at(t, at).unwrap_or(0);
        let long = |t: &[u8], at: usize| u32_at(t, at).map_or(0, |n| n as usize);
        // Entries of `size` bytes after a 32-bit count at `at`, if they fit.
        let entries = |t: &[u8], at: usize, size: usize| {
            let count = long(t, at);
            (count <= t.len().saturating_sub(at + 4) / size).then_some(count)
        };
        let records = entries(table, 6, 11).unwrap_or(0);
        let Some(record) = bsearch(records, |i| u24(table, 10 + 11 * i).cmp(&selector)) else {
            return Variant::None;
        };
        let at = 10 + 11 * record;
        let part = |offset: usize| (offset != 0).then(|| table.get(offset..)).flatten();
        if let Some(defaults) = part(long(table, at + 3)) {
            let count = entries(defaults, 0, 4).unwrap_or(0);
            let found = bsearch(count, |i| {
                let first = u24(defaults, 4 + 4 * i);
                let last = first + u32::from(defaults.get(4 + 4 * i + 3).copied().unwrap_or(0));
                if c < first {
                    std::cmp::Ordering::Greater
                } else if c > last {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            });
            if found.is_some() {
                return Variant::Default;
            }
        }
        let Some(mappings) = part(long(table, at + 7)) else {
            return Variant::None;
        };
        let record = if self.extended { 6 } else { 5 };
        let count = entries(mappings, 0, record).unwrap_or(0);
        let glyph = bsearch(count, |i| u24(mappings, 4 + record * i).cmp(&c)).map(|i| {
            let at = 4 + record * i + 3;
            if self.extended {
                u24(mappings, at)
            } else {
                u32::from(u16_at(mappings, at).unwrap_or(0))
            }
        });
        match glyph.map(u16::try_from) {
            Some(Ok(glyph)) if glyph != 0 => Variant::Glyph(GlyphId(glyph)),
            _ => Variant::None,
        }
    }
}

/// Validates a format 14 subtable or, `extended`, a format 15 one with
/// three-byte glyphs: the selector records ascend and their default and
/// non-default tables fit and ascend below U+110000.
pub(super) fn valid(table: &[u8], extended: bool, steps: &mut Visits) -> Option<()> {
    let fits = |ok: bool| ok.then_some(());
    let long = |at: usize| u32_at(table, at).and_then(|n| usize::try_from(n).ok());
    let record = if extended { 6 } else { 5 };
    fits(table.len() >= 10)?;
    let (length, selectors) = (long(2)?, long(6)?);
    fits(length <= table.len() && length >= 10 && (length - 10) / 11 >= selectors)?;
    let mut last_selector = 1;
    for n in 0..selectors {
        steps.spend(1)?;
        let at = 10 + 11 * n;
        let selector = u24_at(table, at)?;
        let (defaults, mappings) = (long(at + 3)?, long(at + 7)?);
        fits(defaults < length && mappings < length && selector >= last_selector)?;
        last_selector = selector + 1;
        if defaults != 0 {
            let ranges = long(defaults)?;
            fits(ranges <= table.len().checked_sub(defaults + 4)? / 4)?;
            let mut last = 0;
            for i in 0..ranges {
                steps.spend(1)?;
                let at = defaults + 4 + 4 * i;
                let (base, count) = (u24_at(table, at)?, u32::from(*table.get(at + 3)?));
                fits(base + count < 0x11_0000 && base >= last)?;
                last = base + count + 1;
            }
        }
        if mappings != 0 {
            let count = long(mappings)?;
            fits(count <= table.len().checked_sub(mappings + 4)? / record)?;
            let mut last = 0;
            for i in 0..count {
                steps.spend(1)?;
                let code = u24_at(table, mappings + 4 + record * i)?;
                fits(code < 0x11_0000 && code >= last)?;
                last = code + 1;
            }
        }
    }
    Some(())
}
