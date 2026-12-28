//! Format 2: mixed one- and two-byte codes, which a subheader for each high
//! byte maps by the low one.

use super::Visits;
use crate::read::u16_at;

/// Validates a format 2 subtable: the keys and the subheaders they reach fit
/// the table, and each subheader's glyph array lies within the subtable after
/// the subheaders.
pub(super) fn valid(table: &[u8], steps: &mut Visits) -> Option<()> {
    let fits = |ok: bool| ok.then_some(());
    fits(table.len() >= 4)?;
    let length = usize::from(u16_at(table, 2)?);
    fits(length <= table.len() && length >= 6 + 512)?;
    let subheaders = (0..256)
        .map(|n| u16_at(table, 6 + 2 * n).map(|key| usize::from(key >> 3)))
        .try_fold(0, |most, key| key.map(|key| most.max(key)))?;
    let glyph_ids = 518 + (subheaders + 1) * 8;
    fits(glyph_ids <= table.len())?;
    steps.spend(256 + subheaders)?;
    for n in 0..=subheaders {
        let header = Subheader::at(table, 518 + 8 * n);
        if header.count == 0 || header.offset == 0 {
            continue;
        }
        let ids = header.array;
        fits(ids >= glyph_ids && ids + 2 * header.count as usize <= length)?;
    }
    Some(())
}

/// Format 2: the subheader of `code`: the first one for a single byte whose
/// key is zero, else the one its high byte's key names, but not the first;
/// `None` for codes above 0xFFFF.
fn subheader(table: &[u8], code: u32) -> Option<usize> {
    if code >= 0x1_0000 {
        return None;
    }
    let (low, high) = ((code & 0xff) as usize, (code >> 8) as usize);
    let key = |byte: usize| usize::from(u16_at(table, 6 + 2 * byte).unwrap_or(0));
    if high == 0 {
        (key(low) == 0).then_some(518)
    } else {
        let sub = 518 + (key(high) & !7);
        (sub != 518).then_some(sub)
    }
}

/// A format 2 subheader.
#[derive(Clone, Copy, Debug)]
struct Subheader {
    /// The first low byte it maps.
    first: u32,
    count: u32,
    delta: i32,
    /// `idRangeOffset`: zero for no glyph array.
    offset: usize,
    /// Where its glyph array starts in the subtable: the offset counts from
    /// the `idRangeOffset` word itself.
    array: usize,
}

impl Subheader {
    fn at(table: &[u8], sub: usize) -> Self {
        let word = |at: usize| u16_at(table, sub + at).unwrap_or(0);
        let offset = usize::from(word(6));
        Self {
            first: u32::from(word(0)),
            count: u32::from(word(2)),
            delta: i32::from(word(4).cast_signed()),
            offset,
            array: sub + 6 + offset,
        }
    }

    /// The glyph at `position` of its array, the delta added, zero for none.
    fn glyph(&self, table: &[u8], position: u32) -> u16 {
        match u16_at(table, self.array + 2 * position as usize).unwrap_or(0) {
            0 => 0,
            glyph => (i32::from(glyph) + self.delta) as u16,
        }
    }
}

/// Format 2: the glyph of `code`, zero for none.
pub(super) fn glyph(table: &[u8], code: u32) -> u16 {
    let Some(sub) = subheader(table, code) else {
        return 0;
    };
    let header = Subheader::at(table, sub);
    let index = (code & 0xff).wrapping_sub(header.first);
    if index >= header.count || header.offset == 0 {
        return 0;
    }
    header.glyph(table, index)
}

/// Format 2: the first mapped code after `code` and its glyph, by a walk
/// through the subheaders. A subheader that lists low bytes past 0xFF maps
/// none there: they are not codes of its high byte.
pub(super) fn next_mapping(table: &[u8], code: u32, steps: &mut Visits) -> Option<(u32, u32)> {
    let mut code = code.checked_add(1)?;
    while code < 0x1_0000 {
        steps.spend(1)?;
        if let Some(sub) = subheader(table, code) {
            let header = Subheader::at(table, sub);
            let start = header.first;
            let end = (start + header.count).min(0x100);
            let low = code & 0xff;
            if low >= end && code <= 0xff {
                code = 0x100;
                continue;
            }
            if header.offset == 0 {
                // Only a malformed table has no glyphs for its first two-byte code.
                if code == 0x100 {
                    return None;
                }
            } else {
                for low in low.max(start)..end {
                    steps.spend(1)?;
                    let glyph = header.glyph(table, low - start);
                    if glyph != 0 {
                        return Some(((code & !0xff) + low, u32::from(glyph)));
                    }
                }
                if code <= 0xff {
                    // The first subheader has no more single-byte codes.
                    code = 0x100;
                    continue;
                }
            }
        }
        code = if code <= 0xff {
            code + 1
        } else {
            (code & !0xff) + 0x100
        };
    }
    None
}
