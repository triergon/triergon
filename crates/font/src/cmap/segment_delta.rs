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

/// How one segment maps its codes.
#[derive(Clone, Copy, Debug)]
struct Segment {
    start: u32,
    end: u32,
    delta: i32,
    /// Where its glyph array starts in the subtable, if it has one.
    values: Option<usize>,
}

/// Where stepping through a format 4 subtable goes on: a segment, and what
/// it maps once it is read.
#[derive(Debug, Default)]
pub(super) struct SegmentState {
    index: usize,
    segment: Option<Segment>,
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

    /// The first and last code of segment `i`.
    fn codes(&self, i: usize) -> (u32, u32) {
        let start = self.word(16 + 2 * self.segments + 2 * i);
        (start, self.word(14 + 2 * i))
    }

    /// Segment `i`, of the codes `start` to `end`; `None` for one without
    /// glyphs, which validation allows only a last segment for 0xFFFF. Such a
    /// segment whose glyph array lies past the table has delta 1 and no array.
    fn segment(&self, i: usize, (start, end): (u32, u32)) -> Option<Segment> {
        let delta = self.word(16 + 4 * self.segments + 2 * i) as u16;
        let at = 16 + 6 * self.segments + 2 * i;
        let offset = self.word(at) as usize;
        let sentinel = i + 1 == self.segments && start == 0xffff && end == 0xffff;
        let (delta, values) = match offset {
            0 => (i32::from(delta.cast_signed()), None),
            _ if sentinel && at + offset + 2 > self.table.len() => (1, None),
            0xffff => return None,
            _ => (i32::from(delta.cast_signed()), Some(at + offset)),
        };
        Some(Segment {
            start,
            end,
            delta,
            values,
        })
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

    /// The glyph of `code`, zero for none.
    pub(super) fn glyph(&self, code: u32) -> u32 {
        let segment = match self.order {
            _ if code > 0xffff => None,
            SegmentOrder::Unsorted => self.first_not_after(code),
            SegmentOrder::Sorted | SegmentOrder::Overlapping => self.bisect(code),
        };
        match segment {
            None => 0,
            Some(Segment {
                delta,
                values: None,
                ..
            }) => Self::delta_glyph(code, delta),
            Some(Segment {
                start,
                delta,
                values: Some(values),
                ..
            }) => self.array_glyph(values + 2 * (code - start) as usize, delta),
        }
    }

    /// The first segment in table order that holds `code`, unless one before
    /// it starts after the code.
    fn first_not_after(&self, code: u32) -> Option<Segment> {
        for i in 0..self.segments {
            let codes = self.codes(i);
            if code < codes.0 {
                return None;
            }
            if code <= codes.1
                && let Some(segment) = self.segment(i, codes)
            {
                return Some(segment);
            }
        }
        None
    }

    /// The segment that holds `code`, the first of overlapping ones.
    fn bisect(&self, code: u32) -> Option<Segment> {
        let (mut low, mut high) = (0, self.segments);
        while low < high {
            let mut i = (low + high) / 2;
            let mut codes = self.codes(i);
            if code < codes.0 {
                high = i;
            } else if code > codes.1 {
                low = i + 1;
            } else {
                while self.order == SegmentOrder::Overlapping && i > 0 {
                    let before = self.codes(i - 1);
                    if code > before.1 {
                        break;
                    }
                    (i, codes) = (i - 1, before);
                }
                return self.segment(i, codes);
            }
        }
        None
    }

    /// The first code after `code` with a glyph of the face, and the glyph,
    /// from the segment `state` is at on, which it leaves at that code's:
    /// ascending segments hold no later code before it. Unsorted ones are
    /// each read from the first. `steps` counts the segments and codes read.
    pub(super) fn next_mapping(
        &self,
        state: &mut SegmentState,
        code: u32,
        steps: &mut Visits,
    ) -> Option<(u32, u32)> {
        let mut code = code + 1;
        if code > 0xffff {
            return None;
        }
        match self.order {
            SegmentOrder::Sorted => {}
            // The walk's first code maps only as a lookup gives it. A later one
            // also maps through a segment that overlaps the first to hold it.
            SegmentOrder::Overlapping if code == 1 => {
                steps.spend(self.segments)?;
                if !(1..self.glyph_count).contains(&self.glyph(code)) {
                    code += 1;
                }
            }
            SegmentOrder::Overlapping => {}
            SegmentOrder::Unsorted => *state = SegmentState::default(),
        }
        while state.index < self.segments {
            if state.segment.is_none() {
                steps.spend(1)?;
                state.segment = self.segment(state.index, self.codes(state.index));
            }
            if let Some(segment) = &state.segment {
                code = code.max(segment.start);
                if let Some(glyph) = self.next_in(segment, &mut code, steps) {
                    return Some((code, glyph));
                }
            }
            *state = SegmentState {
                index: state.index + 1,
                segment: None,
            };
        }
        None
    }

    /// Moves `code` to the first code from it on that `segment` gives a glyph
    /// of the face, which it returns, or past those it gives none.
    fn next_in(&self, segment: &Segment, code: &mut u32, steps: &mut Visits) -> Option<u32> {
        while *code <= segment.end {
            steps.spend(1)?;
            let glyph = if let Some(values) = segment.values {
                let at = values + 2 * (*code - segment.start) as usize;
                if at > self.table.len() {
                    return None;
                }
                self.array_glyph(at, segment.delta)
            } else {
                self.next_delta_glyph(code, segment.end, segment.delta)?
            };
            if glyph != 0 {
                return Some(glyph);
            }
            *code += 1;
        }
        None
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
