//! Formats 8, 12 and 13: groups of 32-bit codes, in ascending order.

use super::Visits;
use crate::read::{bsearch, u32_at};

/// Groups of formats 8, 12 and 13 at `at` ascend without overlapping.
pub(super) fn ascend(table: &[u8], at: usize, groups: usize, steps: &mut Visits) -> Option<()> {
    // Counted here and added once, so the count stays in a register.
    let cap = groups.min(usize::try_from(steps.0?).unwrap_or(usize::MAX));
    let mut read = 0;
    let mut last = None;
    let ascending = (0..cap).all(|g| {
        read += 1;
        let Some((start, end)) = u32_at(table, at + 12 * g).zip(u32_at(table, at + 4 + 12 * g))
        else {
            return false;
        };
        let ascends = start <= end && last.is_none_or(|last| start > last);
        last = Some(end);
        ascends
    });
    steps.spend(read + usize::from(ascending && cap < groups))?;
    ascending.then_some(())
}

/// A format 8 subtable from where its group count and groups lie as in
/// format 12: past the 8192 bytes of its `is32` bitmap.
pub(super) fn after_bitmap(table: &[u8]) -> Option<&[u8]> {
    table.get(8192..)
}

/// Format 8: the first mapped code after `code` and its glyph, from group
/// `next` on, which it leaves at the group of that code: the groups ascend,
/// so none before it holds a later one. A group whose glyphs would overflow,
/// or whose next glyph is at or above the glyph count, is passed over for
/// the next one from the same code.
pub(super) fn next_mapping(
    table: &[u8],
    code: u32,
    glyph_count: u32,
    next: &mut usize,
    steps: &mut Visits,
) -> Option<(u32, u32)> {
    let mut code = code.checked_add(1)?;
    let table = after_bitmap(table)?;
    let count = u32_at(table, 12)? as usize;
    while *next < count {
        steps.spend(1)?;
        let at = 16 + 12 * *next;
        let (start, end) = (u32_at(table, at)?, u32_at(table, at + 4)?);
        let first = u32_at(table, at + 8)?;
        code = code.max(start);
        while code <= end {
            steps.spend(1)?;
            match first.checked_add(code - start) {
                Some(0) => code = code.checked_add(1)?,
                Some(glyph) if glyph < glyph_count => return Some((code, glyph)),
                _ => break,
            }
        }
        *next += 1;
    }
    None
}

/// Formats 8, 12 and 13: binary search over sorted groups. Format 13 groups
/// map to one glyph, the `consecutive` ones to consecutive glyphs.
pub(super) fn glyph(table: &[u8], code: u32, consecutive: bool) -> Option<u32> {
    let count = usize::try_from(u32_at(table, 12)?).ok()?;
    let word = |at: usize| u32_at(table, at).unwrap_or(0);
    let found = bsearch(count, |g| {
        let (start, end) = (word(16 + 12 * g), word(20 + 12 * g));
        if code < start {
            std::cmp::Ordering::Greater
        } else if code > end {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Equal
        }
    });
    let Some(g) = found else {
        return Some(0);
    };
    let (start, glyph) = (word(16 + 12 * g), word(24 + 12 * g));
    if consecutive {
        glyph.checked_add(code - start)
    } else {
        Some(glyph)
    }
}
