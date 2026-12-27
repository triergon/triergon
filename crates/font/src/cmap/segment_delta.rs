//! Format 4: segments of 16-bit codes, each with a delta or a glyph array.

use super::Visits;
use crate::read::u16_at;

/// The order of a format 4 subtable's segments, as validation finds it,
/// which decides how they are searched; `Sorted` for the other formats.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum SegmentOrder {
    /// Ascending without overlaps: searched by bisection.
    Sorted,
    /// Ascending, some overlapping: by bisection, then for the first that
    /// holds the code.
    Overlapping,
    /// Some starts or ends descend: searched in table order.
    Unsorted,
}

/// Where stepping through a format 4 subtable continues from: the last code
/// it gave and the segment that code is in.
#[derive(Clone, Copy, Debug)]
pub(super) struct SegmentState {
    charcode: u32,
    gindex: u32,
    range: usize,
    start: u32,
    end: u32,
    delta: i32,
    /// Where the segment's glyph array starts in the subtable, if it has one.
    values: Option<usize>,
}

impl SegmentState {
    const NO_CODE: u32 = u32::MAX;
}

impl Default for SegmentState {
    fn default() -> Self {
        Self {
            charcode: Self::NO_CODE,
            gindex: 0,
            range: 0,
            start: 0,
            end: 0,
            delta: 0,
            values: None,
        }
    }
}

/// A format 4 subtable: a linear search through segments validation found
/// unsorted, else a binary search, which for overlapping segments takes the
/// first that holds the code. The arrays are read to the end
/// of the `cmap` table, which bounds glyph arrays; reads past it give zero.
#[derive(Clone, Copy, Debug)]
pub(super) struct SegmentDelta<'a> {
    table: &'a [u8],
    segments: usize,
    order: SegmentOrder,
    glyph_count: u32,
}

impl<'a> SegmentDelta<'a> {
    pub(super) fn new(table: &'a [u8], order: SegmentOrder, glyph_count: u32) -> Self {
        let segments = usize::from(u16_at(table, 6).unwrap_or(0) >> 1);
        Self {
            table,
            segments,
            order,
            glyph_count,
        }
    }

    fn word(&self, at: usize) -> u32 {
        u16_at(self.table, at).map_or(0, u32::from)
    }

    fn short(&self, at: usize) -> i32 {
        i32::from(self.word(at) as u16 as i16)
    }

    /// Repairs a last segment 0xFFFF..0xFFFF whose glyph array lies past the
    /// table: delta 1 and no array. `at` is its offset word.
    fn last_fix(
        &self,
        i: usize,
        start: u32,
        end: u32,
        at: usize,
        delta: &mut i32,
        offset: &mut u32,
    ) {
        if i + 1 >= self.segments
            && start == 0xffff
            && end == 0xffff
            && *offset != 0
            && at + *offset as usize + 2 > self.table.len()
        {
            *delta = 1;
            *offset = 0;
        }
    }

    /// A glyph array entry adjusted by `delta`: zero for an empty entry or
    /// one past the glyph count.
    fn array_glyph(&self, at: usize, delta: i32) -> u32 {
        match self.word(at) {
            0 => 0,
            g => match (g as i32).wrapping_add(delta) as u32 & 0xffff {
                g if g >= self.glyph_count => 0,
                g => g,
            },
        }
    }

    const fn delta_glyph(code: u32, delta: i32) -> u32 {
        (code as i32).wrapping_add(delta) as u32 & 0xffff
    }

    /// A glyph within the face, or zero after jumping to the next wrap of
    /// the 16-bit glyph index. A segment with no wrap left yields `None`.
    fn next_delta_glyph(&self, code: &mut u32, end: u32, delta: i32) -> Option<u32> {
        let glyph = Self::delta_glyph(*code, delta);
        if glyph < self.glyph_count {
            return Some(glyph);
        }
        let (start, last) = (*code as i32 + delta, end as i32 + delta);
        let boundary = if start < 0 { 0 } else { 0x1_0000 };
        if start >= boundary || last < boundary {
            return None;
        }
        *code = (boundary - delta) as u32;
        Some(0)
    }

    /// The glyph of `code`, zero for none.
    pub(super) fn char_index(&self, code: u32) -> u32 {
        if code >= 0x1_0000 {
            0
        } else if self.order == SegmentOrder::Unsorted {
            self.linear::<false>(code, &mut Visits(None)).1
        } else {
            self.binary::<false>(code, &mut Visits(None)).1
        }
    }

    /// The code after `code` that maps, and its glyph (zero at the end).
    /// `steps` counts the segments and codes it passes over.
    pub(super) fn char_next(
        &self,
        state: &mut SegmentState,
        code: u32,
        steps: &mut Visits,
    ) -> (u32, u32) {
        if code >= 0xffff {
            return (code, 0);
        }
        if self.order == SegmentOrder::Unsorted {
            return self.linear::<true>(code, steps);
        }
        if code == state.charcode {
            self.next(state, steps);
            let gindex = state.gindex;
            return (if gindex != 0 { state.charcode } else { code }, gindex);
        }
        let (charcode, gindex, mid, end) = self.binary::<true>(code, steps);
        if self.segments == 0 {
            return (code, 0);
        }
        // Where the search stopped is the nearest segment to the code.
        let mid = if charcode > end { mid + 1 } else { mid };
        if mid == self.segments && charcode > end {
            return (code, 0);
        }
        if !self.set_range(state, mid, steps) {
            return (if gindex != 0 { charcode } else { code }, gindex);
        }
        state.charcode = charcode;
        let gindex = if gindex != 0 {
            state.gindex = gindex;
            gindex
        } else {
            self.next(state, steps);
            state.gindex
        };
        (if gindex != 0 { state.charcode } else { code }, gindex)
    }

    /// Searches the segments in table order for `code`, or with `next` for
    /// the first mapped code after it: the code found and its glyph, zero
    /// for none.
    fn linear<const NEXT: bool>(&self, code: u32, steps: &mut Visits) -> (u32, u32) {
        let n = self.segments;
        if n == 0 {
            return (code, 0);
        }
        let mut charcode = code + u32::from(NEXT);
        let mut gindex = 0;
        'segments: for i in 0..n {
            if NEXT && steps.spend(1).is_none() {
                return (code, 0);
            }
            let end = self.word(14 + 2 * i);
            let start = self.word(16 + 2 * n + 2 * i);
            if charcode < start {
                if NEXT {
                    charcode = start;
                } else {
                    break;
                }
            }
            while charcode <= end {
                if NEXT && steps.spend(1).is_none() {
                    return (code, 0);
                }
                let at = 16 + 6 * n + 2 * i;
                let mut delta = self.short(16 + 4 * n + 2 * i);
                let mut offset = self.word(at);
                self.last_fix(i, start, end, at, &mut delta, &mut offset);
                if offset == 0xffff {
                    continue 'segments;
                }
                if offset != 0 {
                    let r = at + offset as usize + 2 * (charcode - start) as usize;
                    if NEXT && r > self.table.len() {
                        continue 'segments;
                    }
                    gindex = self.array_glyph(r, delta);
                } else if NEXT {
                    let Some(glyph) = self.next_delta_glyph(&mut charcode, end, delta) else {
                        continue 'segments;
                    };
                    gindex = glyph;
                } else {
                    gindex = Self::delta_glyph(charcode, delta);
                }
                if NEXT && gindex == 0 {
                    if charcode >= 0xffff {
                        break 'segments;
                    }
                    charcode += 1;
                    continue;
                }
                break 'segments;
            }
        }
        (if NEXT { charcode } else { code }, gindex)
    }

    /// Searches the segments by bisection for `code`, or with `next` for the
    /// code after it: the code, its glyph, and the segment and end the search
    /// stopped at, from which stepping goes on.
    fn binary<const NEXT: bool>(&self, code: u32, steps: &mut Visits) -> (u32, u32, usize, u32) {
        let n = self.segments;
        if n == 0 {
            return (code, 0, 0, 0);
        }
        let n2 = 2 * n;
        let mut charcode = code + u32::from(NEXT);
        let mut gindex = 0;
        let (mut min, mut max) = (0, n);
        let (mut mid, mut end);
        loop {
            if NEXT && steps.spend(1).is_none() {
                return (code, 0, 0, 0);
            }
            mid = (min + max) >> 1;
            let mut p = 14 + 2 * mid;
            end = self.word(p);
            p += 2 + n2;
            let mut start = self.word(p);
            if charcode < start {
                max = mid;
            } else if charcode > end {
                min = mid + 1;
            } else {
                p += n2;
                let mut delta = self.short(p);
                p += n2;
                let mut offset = self.word(p);
                self.last_fix(mid, start, end, p, &mut delta, &mut offset);
                if self.order == SegmentOrder::Overlapping {
                    // The first segment holding the code.
                    let mut first = mid;
                    while first > 0 {
                        if NEXT && steps.spend(1).is_none() {
                            return (code, 0, 0, 0);
                        }
                        if charcode > self.word(14 + 2 * (first - 1)) {
                            break;
                        }
                        first -= 1;
                    }
                    if first != mid {
                        mid = first;
                        p = 14 + 2 * mid;
                        end = self.word(p);
                        p += 2 + n2;
                        start = self.word(p);
                        p += n2;
                        delta = self.short(p);
                        p += n2;
                        offset = self.word(p);
                    }
                }
                // Only a last segment for 0xFFFF passes validation so.
                if offset == 0xffff {
                    break;
                }
                if offset != 0 {
                    let r = p + offset as usize + 2 * charcode.wrapping_sub(start) as usize;
                    if NEXT && r > self.table.len() {
                        break;
                    }
                    gindex = self.array_glyph(r, delta);
                } else if NEXT {
                    gindex = self
                        .next_delta_glyph(&mut charcode, end, delta)
                        .unwrap_or(0);
                } else {
                    gindex = Self::delta_glyph(charcode, delta);
                }
                break;
            }
            if min >= max {
                break;
            }
        }
        (charcode, gindex, mid, end)
    }

    /// Moves the state to the first segment from `range` whose glyphs are
    /// not missing, or returns `false` past the last.
    fn set_range(&self, state: &mut SegmentState, mut range: usize, steps: &mut Visits) -> bool {
        let n = self.segments;
        while range < n {
            if steps.spend(1).is_none() {
                return false;
            }
            let mut p = 14 + 2 * range;
            state.end = self.word(p);
            p += 2 + 2 * n;
            state.start = self.word(p);
            p += 2 * n;
            state.delta = self.short(p);
            p += 2 * n;
            let mut offset = self.word(p);
            let (start, end) = (state.start, state.end);
            self.last_fix(range, start, end, p, &mut state.delta, &mut offset);
            if offset != 0xffff {
                state.values = (offset != 0).then_some(p + offset as usize);
                state.range = range;
                return true;
            }
            range += 1;
        }
        false
    }

    /// Moves the state to the code after its own that maps, from its segment
    /// on.
    fn next(&self, state: &mut SegmentState, steps: &mut Visits) {
        let mut charcode = state.charcode.wrapping_add(1);
        if charcode < state.start {
            charcode = state.start;
        }
        loop {
            let (end, delta) = (state.end, state.delta);
            'segment: {
                if charcode > end {
                    break 'segment;
                }
                if let Some(values) = state.values {
                    let mut p = values + 2 * (charcode - state.start) as usize;
                    if p > self.table.len() {
                        break 'segment;
                    }
                    loop {
                        if steps.spend(1).is_none() {
                            return;
                        }
                        let g = self.word(p);
                        p += 2;
                        if g != 0 {
                            let g = (g as i32).wrapping_add(delta) as u32 & 0xffff;
                            if g != 0 {
                                (state.charcode, state.gindex) = (charcode, g);
                                return;
                            }
                        }
                        charcode += 1;
                        if charcode > end {
                            break;
                        }
                    }
                } else {
                    loop {
                        if steps.spend(1).is_none() {
                            return;
                        }
                        let Some(g) = self.next_delta_glyph(&mut charcode, end, delta) else {
                            break 'segment;
                        };
                        if g != 0 {
                            (state.charcode, state.gindex) = (charcode, g);
                            return;
                        }
                        charcode += 1;
                        if charcode > end {
                            break;
                        }
                    }
                }
            }
            if !self.set_range(state, state.range + 1, steps) {
                break;
            }
            if charcode < state.start {
                charcode = state.start;
            }
        }
        (state.charcode, state.gindex) = (SegmentState::NO_CODE, 0);
    }
}

/// Validates a format 4 subtable: the segment arrays fit the rest of the
/// `cmap` table, no segment starts after it ends, and glyph-array offsets
/// stay within the table, but for a final 0xFFFF segment. Returns the order
/// of its segments.
pub(super) fn valid(table: &[u8], steps: &mut Visits) -> Option<SegmentOrder> {
    let limit = table.len();
    let fits = |ok: bool| ok.then_some(());
    // The subtable is measured to the end of `cmap`, whatever its length says.
    fits(limit >= 16)?;
    let segments = usize::from(u16_at(table, 6)? / 2);
    fits(limit >= 16 + 8 * segments)?;
    steps.spend(segments)?;
    let (starts, offsets) = (16 + 2 * segments, 16 + 6 * segments);
    let glyph_ids = offsets + 2 * segments;
    let (mut order, mut last_start, mut last_end) = (SegmentOrder::Sorted, 0, 0);
    for n in 0..segments {
        let end = usize::from(u16_at(table, 14 + 2 * n)?);
        let start = usize::from(u16_at(table, starts + 2 * n)?);
        let offset = usize::from(u16_at(table, offsets + 2 * n)?);
        fits(start <= end)?;
        // Overlapping segments pass at the default level, ordered or not.
        if n > 0 && start <= last_end {
            order = order.max(if last_start > start || last_end > end {
                SegmentOrder::Unsorted
            } else {
                SegmentOrder::Overlapping
            });
        }
        (last_start, last_end) = (start, end);
        let sentinel = n == segments - 1 && start == 0xffff && end == 0xffff;
        if offset == 0xffff {
            fits(sentinel)?;
        } else if offset != 0 && !sentinel {
            let array = offsets + 2 * n + offset;
            fits(array >= glyph_ids && array + 2 * (end - start + 1) <= limit)?;
        }
    }
    Some(order)
}
