//! The glyph analysis the auto-hinter's writing systems share: an outline's
//! points with their directions and weak or strong roles, the segments and
//! edges found along each dimension, and the alignment of points to hinted
//! edges and between them. Translated from FreeType 2.15.0 (see
//! `docs/provenance.md`).
//!
//! Points, segments and edges refer to each other by index. Their font-unit
//! coordinates and extents are kept in 16 bits and wrap there; scaled
//! positions wrap in 32 bits (see [`crate::fixed::wrap32`]).

use crate::Orientation;
use crate::fixed::wrap32::{abs, div_fix, mul_div, mul_fix, pix_round};
use crate::fixed_list::FixedList;
use crate::outline::{Outline, PointKind};
use crate::work::charge;
use triergon_core::{Budget, BudgetVec, Result, WorkBudget};

/// A dimension to hint along.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Dimension {
    /// x coordinates: vertical segments and edges.
    Horizontal,
    /// y coordinates: horizontal segments and edges.
    Vertical,
}

impl Dimension {
    pub(super) const BOTH: [Self; 2] = [Self::Horizontal, Self::Vertical];

    pub(super) const fn index(self) -> usize {
        match self {
            Self::Horizontal => 0,
            Self::Vertical => 1,
        }
    }
    pub(super) const fn touch(self) -> PointFlags {
        match self {
            Self::Horizontal => PointFlags::TOUCH_X,
            Self::Vertical => PointFlags::TOUCH_Y,
        }
    }
}

/// Principal directions, or no direction for a point off either axis.
#[repr(i8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Direction {
    #[default]
    Unassigned = 0,
    Right = 1,
    Left = -1,
    Up = 2,
    Down = -2,
    None = 4,
}

impl Direction {
    pub(super) const fn axis(self) -> u8 {
        (self as i8).unsigned_abs()
    }

    pub(super) const fn opposite(self, other: Self) -> bool {
        self as i8 == -(other as i8)
    }
}

/// The outline-point kind and its state during hinting.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct PointFlags(u16);

impl PointFlags {
    pub(super) const EMPTY: Self = Self(0);
    const CONIC: Self = Self(1 << 0);
    const CUBIC: Self = Self(1 << 1);
    pub(super) const CONTROL: Self = Self::CONIC.union(Self::CUBIC);
    pub(super) const TOUCH_X: Self = Self(1 << 2);
    pub(super) const TOUCH_Y: Self = Self(1 << 3);
    /// A candidate for weak interpolation.
    const WEAK: Self = Self(1 << 4);
    /// Kept out of segments.
    pub(super) const IGNORE: Self = Self(1 << 6);

    pub(super) const fn intersects(self, mask: Self) -> bool {
        self.0 & mask.0 != 0
    }

    pub(super) const fn union(self, mask: Self) -> Self {
        Self(self.0 | mask.0)
    }

    pub(super) fn insert(&mut self, flag: Self) {
        self.0 |= flag.0;
    }
}

/// Properties shared by an edge and the segments that form it.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct EdgeFlags(u8);

impl EdgeFlags {
    pub(in super::super) const EMPTY: Self = Self(0);
    pub(in super::super) const ROUND: Self = Self(1 << 0);
    pub(in super::super) const SERIF: Self = Self(1 << 1);
    pub(in super::super) const DONE: Self = Self(1 << 2);
    /// Aligned to a neutral blue zone.
    pub(in super::super) const NEUTRAL: Self = Self(1 << 3);
    /// Not to be aligned to a blue zone.
    pub(in super::super) const NO_BLUE: Self = Self(1 << 4);

    #[inline]
    pub(in super::super) const fn contains(self, flag: Self) -> bool {
        self.0 & flag.0 != 0
    }

    #[inline]
    pub(in super::super) fn insert(&mut self, flag: Self) {
        self.0 |= flag.0;
    }

    #[inline]
    pub(in super::super) fn remove(&mut self, flag: Self) {
        self.0 &= !flag.0;
    }
}

/// The direction of a vector, or none when its arms do not differ enough
/// (by a factor of 14, about 4.1 degrees).
pub(super) fn direction_of(dx: i64, dy: i64) -> Direction {
    let (direction, long, short) = if dy >= dx {
        if dy >= -dx {
            (Direction::Up, dy, dx)
        } else {
            (Direction::Left, -dx, dy)
        }
    } else if dy >= -dx {
        (Direction::Right, dx, dy)
    } else {
        (Direction::Down, -dy, dx)
    };
    if long <= 14 * short.abs() {
        Direction::None
    } else {
        direction
    }
}

/// An unscaled position from a font outline.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct FontPosition(i32);

impl FontPosition {
    pub(super) const ZERO: Self = Self(0);

    pub(super) const fn from_units(units: i64) -> Self {
        Self(units as i32)
    }

    pub(super) const fn units(self) -> i64 {
        self.0 as i64
    }
}

/// A blue-zone position in font units and its scaled and fitted positions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct BluePosition {
    pub(super) org: FontPosition,
    pub(super) cur: PixelPosition,
    pub(super) fit: PixelPosition,
}

impl BluePosition {
    pub(super) const fn new(org: i64) -> Self {
        Self {
            org: FontPosition::from_units(org),
            cur: PixelPosition::ZERO,
            fit: PixelPosition::ZERO,
        }
    }

    /// Scales a blue zone and rounds its reference when its overshoot fits.
    pub(super) fn scale_blue(&mut self, shoot: &mut Self, scale: HintScale) -> Option<i64> {
        self.cur = scale.position(self.org.units());
        shoot.cur = scale.position(shoot.org.units());
        shoot.fit = shoot.cur;
        let distance = scale.pixels(self.org.units() - shoot.org.units());
        let overshoot = (-48..=48).contains(&distance).then_some(distance);
        self.fit = overshoot.map_or(self.cur, |_| self.cur.rounded());
        overshoot
    }
}

/// Sorts the widths and replaces each cluster no wider than `threshold` by
/// one width. Each sum is divided by the index after the cluster. An empty
/// list produces a single zero width.
pub(super) fn sort_and_quantize_widths(widths: &mut FixedList<i64, 16>, threshold: i64) {
    if widths.is_empty() {
        widths.push(0);
    }
    if widths.len() == 1 {
        return;
    }
    let count = widths.len();
    let table = widths.as_mut_slice();
    table.sort_unstable();
    let mut start = 0;
    let mut current = table[0];
    let mut i = 1;
    while i < count {
        if table[i] - current > threshold || i == count - 1 {
            if table[i] - current <= threshold && i == count - 1 {
                i += 1;
            }
            let mut sum = 0;
            for width in &mut table[start..i] {
                sum += *width;
                *width = 0;
            }
            table[start] = sum / i as i64;
            if i + 1 < count {
                start = i + 1;
                current = table[start];
            }
        }
        i += 1;
    }
    let mut kept = 1;
    for i in 1..count {
        if table[i] != 0 {
            table[kept] = table[i];
            kept += 1;
        }
    }
    widths.truncate(kept);
}

/// An outline point under hinting.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Point {
    pub(super) flags: PointFlags,
    /// The direction of the vector into the point.
    pub(super) in_dir: Direction,
    /// The direction of the vector out of it.
    pub(super) out_dir: Direction,
    /// The scaled position before hinting.
    pub(super) ox: PixelPosition,
    pub(super) oy: PixelPosition,
    /// The position in font units, as 16 bits.
    pub(super) fx: i16,
    pub(super) fy: i16,
    /// The current position.
    pub(super) x: PixelPosition,
    pub(super) y: PixelPosition,
    /// Indices of the next and previous strong points while loading hints.
    pub(super) next_strong: u32,
    pub(super) previous_strong: u32,
    pub(super) next: usize,
    pub(super) prev: usize,
}

impl Point {
    pub(super) fn font_units(&self, dim: Dimension) -> (i64, i64) {
        let (x, y) = (i64::from(self.fx), i64::from(self.fy));
        match dim {
            Dimension::Horizontal => (x, y),
            Dimension::Vertical => (y, x),
        }
    }

    fn original(&self, dim: Dimension) -> PixelPosition {
        match dim {
            Dimension::Horizontal => self.ox,
            Dimension::Vertical => self.oy,
        }
    }

    pub(super) fn fitted(&self, dim: Dimension) -> PixelPosition {
        match dim {
            Dimension::Horizontal => self.x,
            Dimension::Vertical => self.y,
        }
    }

    pub(super) fn set_fitted(&mut self, dim: Dimension, position: PixelPosition) {
        match dim {
            Dimension::Horizontal => self.x = position,
            Dimension::Vertical => self.y = position,
        }
    }

    fn font_delta_from(&self, origin: &Self) -> (i64, i64) {
        (
            i64::from(self.fx) - i64::from(origin.fx),
            i64::from(self.fy) - i64::from(origin.fy),
        )
    }
}

/// Index in one axis's segment array.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct SegmentId(pub(in super::super) usize);

/// Index in one axis's edge array.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct EdgeId(pub(in super::super) usize);

impl EdgeId {
    pub(super) const fn next(self) -> Self {
        Self(self.0 + 1)
    }

    pub(super) fn before(self) -> impl DoubleEndedIterator<Item = Self> {
        (0..self.0).map(Self)
    }

    pub(super) fn until(self, end: Self) -> impl Iterator<Item = Self> {
        (self.0..end.0).map(Self)
    }
}

impl From<EdgeId> for usize {
    fn from(value: EdgeId) -> Self {
        value.0
    }
}

impl From<SegmentId> for usize {
    fn from(value: SegmentId) -> Self {
        value.0
    }
}

/// Storage addressed by indexes in one axis.
#[repr(transparent)]
#[derive(Debug)]
pub(super) struct Records<S, I>(S, std::marker::PhantomData<I>);

impl<T, I> Records<BudgetVec<T>, I> {
    fn new(budget: &Budget) -> Self {
        Self(BudgetVec::new(budget), std::marker::PhantomData)
    }

    pub(super) fn view(&self) -> Records<&[T], I> {
        Records(self.as_slice(), std::marker::PhantomData)
    }

    pub(super) fn view_mut(&mut self) -> Records<&mut [T], I> {
        Records(self.as_mut_slice(), std::marker::PhantomData)
    }
}

impl<S, I> std::ops::Deref for Records<S, I> {
    type Target = S;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<S, I> std::ops::DerefMut for Records<S, I> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<T, S: std::ops::Deref<Target = [T]>, I: Into<usize>> std::ops::Index<I> for Records<S, I> {
    type Output = T;

    fn index(&self, index: I) -> &Self::Output {
        &self.0[index.into()]
    }
}

impl<T, S: std::ops::DerefMut<Target = [T]>, I: Into<usize>> std::ops::IndexMut<I>
    for Records<S, I>
{
    fn index_mut(&mut self, index: I) -> &mut Self::Output {
        &mut self.0[index.into()]
    }
}

type Edges = Records<BudgetVec<Edge>, EdgeId>;
pub(super) type EdgeSlice<'a> = Records<&'a mut [Edge], EdgeId>;
type Segments = Records<BudgetVec<Segment>, SegmentId>;
pub(super) type SegmentSlice<'a> = Records<&'a [Segment], SegmentId>;
pub(super) type SegmentSliceMut<'a> = Records<&'a mut [Segment], SegmentId>;

/// Fits a blue edge, returning its opposite edge when that edge still
/// needs to follow the stem width.
#[inline]
pub(super) fn place_blue<const LATIN: bool>(
    edges: &mut EdgeSlice<'_>,
    edge: EdgeId,
) -> Option<(EdgeId, Option<EdgeId>)> {
    if edges[edge].flags.contains(EdgeFlags::DONE) {
        return None;
    }
    let link = edges[edge].link;
    if LATIN
        && let Some(link) = link
        && edges[edge].blue_edge.is_some()
        && edges[link].blue_edge.is_some()
    {
        // Of two blue edges, a neutral edge yields to its partner.
        let neutral = [link, edge]
            .into_iter()
            .find(|&id| edges[id].flags.contains(EdgeFlags::NEUTRAL));
        if let Some(id) = neutral {
            edges[id].blue_edge = None;
            edges[id].flags.remove(EdgeFlags::NEUTRAL);
        }
    }
    let (blued, blue, opposite) = if let Some(blue) = edges[edge].blue_edge {
        (edge, blue, link)
    } else {
        let link = link?;
        (link, edges[link].blue_edge?, Some(edge))
    };
    edges[blued].pos = blue;
    edges[blued].flags.insert(EdgeFlags::DONE);
    Some((blued, opposite.filter(|&id| edges[id].blue_edge.is_none())))
}

/// Keeps the three vertical stems of an m evenly spaced when they began that
/// way. CJK requires adjacent linked edges and measures spacing in 32 bits.
#[inline]
pub(super) fn balance_three_stems<const CJK: bool>(edges: &mut EdgeSlice<'_>, dim: Dimension) {
    if dim != Dimension::Horizontal {
        return;
    }
    let count = edges.len();
    let [first, middle, last] = match count {
        6 => [0, 2, 4],
        12 => [1, 5, 9],
        _ => return,
    }
    .map(EdgeId);
    let span = 2 * edges[middle].opos.bits() - edges[first].opos.bits() - edges[last].opos.bits();
    if CJK
        && [first, middle, last]
            .into_iter()
            .any(|edge| edges[edge].link != Some(edge.next()))
    {
        return;
    }
    if abs(span) >= 8 {
        return;
    }
    let placement = 2 * edges[middle].pos.bits() - edges[first].pos.bits();
    let delta = PixelDelta::from_bits(placement - edges[last].pos.bits());
    let linked = edges[last].link;
    let mut shift = |edge: EdgeId| edges[edge].pos = edges[edge].pos.shifted(delta);
    shift(last);
    if let Some(linked) = linked {
        shift(linked);
    }
    if count == 12 {
        shift(EdgeId(8));
        shift(EdgeId(11));
    }
    edges[last].flags.insert(EdgeFlags::DONE);
    if let Some(linked) = linked {
        edges[linked].flags.insert(EdgeFlags::DONE);
    }
}

/// A segment: consecutive points about aligned along a dimension.
#[derive(Clone, Copy, Debug)]
pub(super) struct Segment {
    pub(super) flags: EdgeFlags,
    pub(super) dir: Direction,
    /// The position across the segment, in font units.
    pub(super) pos: i16,
    /// Half its spread in position.
    pub(super) delta: i16,
    pub(super) min_coord: i16,
    pub(super) max_coord: i16,
    pub(super) height: i16,
    pub(super) edge: Option<EdgeId>,
    /// The next segment of the same edge, circularly.
    pub(super) edge_next: Option<SegmentId>,
    /// The segment it forms a stem with.
    pub(super) link: Option<SegmentId>,
    /// The primary segment of a serif.
    pub(super) serif: Option<SegmentId>,
    pub(super) score: i64,
    /// How far it overlaps the segment it links to, along the dimension;
    /// only the CJK writing system's linking keeps it.
    pub(super) len: i64,
    pub(super) first: usize,
    pub(super) last: usize,
}

impl Segment {
    /// A new segment: unlinked, with the score a link has to beat.
    pub(super) const NEW: Self = Self {
        flags: EdgeFlags::EMPTY,
        dir: Direction::Unassigned,
        pos: 0,
        delta: 0,
        min_coord: 0,
        max_coord: 0,
        height: 0,
        edge: None,
        edge_next: None,
        link: None,
        serif: None,
        score: 32000,
        len: 0,
        first: 0,
        last: 0,
    };
}

/// A signed 26.6 position, with wraparound at 32 bits.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct PixelPosition(i32);

impl PixelPosition {
    pub(super) const ZERO: Self = Self(0);
    pub(super) const EMPTY_EXTENT: (Self, Self) = (Self(i32::MAX), Self(i32::MIN));

    pub(super) const fn from_bits(bits: i64) -> Self {
        Self(bits as i32)
    }

    pub(super) const fn bits(self) -> i64 {
        self.0 as i64
    }

    pub(super) const fn shifted(self, delta: PixelDelta) -> Self {
        Self(self.0.wrapping_add(delta.0))
    }

    pub(super) const fn distance_from(self, other: Self) -> PixelDelta {
        PixelDelta(self.0.wrapping_sub(other.0))
    }

    pub(super) const fn rounded(self) -> Self {
        Self::from_bits(pix_round(self.bits()))
    }
}

/// A signed 26.6 displacement with two's-complement wrapping.
#[repr(transparent)]
#[derive(Clone, Copy, Debug)]
pub(super) struct PixelDelta(i32);

impl PixelDelta {
    pub(super) const ZERO: Self = Self(0);

    pub(super) const fn from_bits(bits: i64) -> Self {
        Self(bits as i32)
    }

    pub(super) const fn bits(self) -> i64 {
        self.0 as i64
    }
}

/// A signed 16.16 ratio for scaling and interpolation.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct HintScale(i32);

impl HintScale {
    pub(super) const ZERO: Self = Self(0);

    pub(super) const fn from_bits(bits: i64) -> Self {
        Self(bits as i32)
    }

    pub(super) const fn bits(self) -> i64 {
        self.0 as i64
    }

    fn ratio(numerator: i64, denominator: i64) -> Self {
        Self::from_bits(div_fix(numerator, denominator))
    }

    pub(super) fn units(self, scaled: i64) -> i64 {
        div_fix(scaled, self.bits())
    }

    pub(super) const fn pixels(self, units: i64) -> i64 {
        mul_fix(units, self.bits())
    }

    pub(super) const fn position(self, units: i64) -> PixelPosition {
        PixelPosition::from_bits(self.pixels(units))
    }

    pub(super) fn adjusted(self, fitted: i64, original: i64) -> Self {
        Self::from_bits(mul_div(self.bits(), fitted, original))
    }

    pub(super) const fn difference(self, previous: Self) -> Self {
        Self(self.0.wrapping_sub(previous.0))
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct HintScales {
    pub(super) x: HintScale,
    pub(super) y: HintScale,
}

impl HintScales {
    pub(super) const fn new(x: i64, y: i64) -> Self {
        Self {
            x: HintScale::from_bits(x),
            y: HintScale::from_bits(y),
        }
    }

    pub(super) const fn along(self, dimension: Dimension) -> HintScale {
        match dimension {
            Dimension::Horizontal => self.x,
            Dimension::Vertical => self.y,
        }
    }
}

/// An edge: segments at about the same position.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Edge {
    /// The position in font units.
    pub(super) fpos: i16,
    /// The scaled position before hinting.
    pub(super) opos: PixelPosition,
    /// The hinted position.
    pub(super) pos: PixelPosition,
    pub(super) flags: EdgeFlags,
    pub(super) dir: Direction,
    /// The scale to the next edge, computed when first needed.
    pub(super) scale: HintScale,
    /// The fitted position of the blue zone edge it aligns to.
    pub(super) blue_edge: Option<PixelPosition>,
    pub(super) link: Option<EdgeId>,
    pub(super) serif: Option<EdgeId>,
    pub(super) first: SegmentId,
    pub(super) last: SegmentId,
}

/// The segments and edges of one dimension.
#[derive(Debug)]
pub(super) struct AxisHints {
    pub(super) segments: Segments,
    /// Sorted by position, ascending, or descending for vertical edges of
    /// scripts hinted top to bottom.
    pub(super) edges: Edges,
    /// The direction of the outline's outer contours along the dimension.
    pub(super) major_dir: Direction,
}

impl AxisHints {
    fn new(budget: &Budget) -> Self {
        Self {
            segments: Segments::new(budget),
            edges: Edges::new(budget),
            major_dir: Direction::None,
        }
    }

    /// Makes room for a new edge at `fpos` in direction `dir`, keeping the
    /// edges in order; returns its index. An edge in the minor direction
    /// goes before edges at the same position in the major one.
    pub(super) fn new_edge(
        &mut self,
        fpos: i16,
        dir: Direction,
        top_to_bottom: bool,
    ) -> Result<EdgeId> {
        let mut at = self.edges.len();
        self.edges.try_push(Edge::default()).map_err(|e| e.error)?;
        let edges = self.edges.as_mut_slice();
        while at > 0 {
            let before = edges[at - 1];
            let ordered = if top_to_bottom {
                before.fpos > fpos
            } else {
                before.fpos < fpos
            };
            if ordered || (before.fpos == fpos && dir == self.major_dir) {
                break;
            }
            edges[at] = before;
            at -= 1;
        }
        Ok(EdgeId(at))
    }
}

/// The hints of one glyph.
#[derive(Debug)]
pub(super) struct GlyphHints {
    pub(super) scales: HintScales,
    pub(super) points: BudgetVec<Point>,
    /// The first point of each contour.
    pub(super) contours: BudgetVec<usize>,
    /// Each contour's vertical extrema, as the accent adjustments last
    /// measured them.
    pub(super) y_extents: BudgetVec<(PixelPosition, PixelPosition)>,
    pub(super) axis: [AxisHints; 2],
}

fn find_directions(points: &mut [Point], contours: &[usize], near_limit: i64) {
    // In and out directions: vectors to near points accumulate into the
    // next one that is not near, and the points between are weak.
    let near_limit2 = 2 * near_limit - 1;
    for &contour in contours {
        // The first point may be inside a run of near points: start
        // after the run.
        let mut first = contour;
        let mut prev = points[first].prev;
        while prev != contour {
            let (dx, dy) = points[first].font_delta_from(&points[prev]);
            if dx.abs() + dy.abs() >= near_limit2 {
                break;
            }
            first = prev;
            prev = points[prev].prev;
        }
        let mut current = first;
        let (mut out_x, mut out_y) = (0, 0);
        let mut next = first;
        loop {
            let point = next;
            next = points[point].next;
            let (dx, dy) = points[next].font_delta_from(&points[point]);
            out_x += dx;
            out_y += dy;
            if out_x.abs() + out_y.abs() < near_limit {
                points[next].flags.insert(PointFlags::WEAK);
            } else {
                link_strong(points, current, next);
                let out_dir = direction_of(out_x, out_y);
                points[current].out_dir = out_dir;
                current = points[current].next;
                while current != next {
                    points[current].in_dir = out_dir;
                    points[current].out_dir = out_dir;
                    current = points[current].next;
                }
                points[next].in_dir = out_dir;
                link_strong(points, current, first);
                out_x = 0;
                out_y = 0;
            }
            if next == first {
                break;
            }
        }
    }
}

fn weaken_flat_points(points: &mut [Point]) {
    // Vectors into one quadrant act as one long vector: the points
    // between are weak.
    for i in 0..points.len() {
        let p = points[i];
        if p.flags.intersects(PointFlags::WEAK)
            || p.in_dir != Direction::None
            || p.out_dir != Direction::None
        {
            continue;
        }
        let (next, prev) = (p.next_strong as usize, p.previous_strong as usize);
        let (in_x, in_y) = p.font_delta_from(&points[prev]);
        let (out_x, out_y) = points[next].font_delta_from(&p);
        if (in_x ^ out_x) >= 0 && (in_y ^ out_y) >= 0 {
            points[i].flags.insert(PointFlags::WEAK);
            link_strong(points, prev, next);
        }
    }
    // The remaining weak points; every other point is strong.
    for i in 0..points.len() {
        let p = points[i];
        if p.flags.intersects(PointFlags::WEAK) {
            continue;
        }
        let weak = if p.flags.intersects(PointFlags::CONTROL) {
            true
        } else if p.out_dir == p.in_dir {
            if p.out_dir != Direction::None {
                // Inside a horizontal or vertical segment.
                true
            } else {
                let (next, prev) = (p.next_strong as usize, p.previous_strong as usize);
                let (in_x, in_y) = p.font_delta_from(&points[prev]);
                let (out_x, out_y) = points[next].font_delta_from(&p);
                let flat = corner_is_flat(in_x, in_y, out_x, out_y);
                if flat {
                    link_strong(points, prev, next);
                }
                flat
            }
        } else {
            // A spike.
            p.in_dir.opposite(p.out_dir)
        };
        if weak {
            points[i].flags.insert(PointFlags::WEAK);
        }
    }
}

impl GlyphHints {
    /// Empty hints at a zero scale, their storage charged to `budget`.
    pub(super) fn new(budget: &Budget) -> Self {
        Self {
            scales: HintScales::default(),
            points: BudgetVec::new(budget),
            contours: BudgetVec::new(budget),
            y_extents: BudgetVec::new(budget),
            axis: [AxisHints::new(budget), AxisHints::new(budget)],
        }
    }

    /// Loads the points of `outline`, in font units, scaling them by `scale`. Finds each point's directions and whether it
    /// is weak.
    ///
    /// Vectors shorter than a threshold of 20/2048 em (taxicab length) are
    /// accumulated with their neighbours, which become weak; so do points
    /// within a run of vectors into one quadrant, control points, points
    /// inside a straight segment, flat corners and spikes. The major
    /// directions follow the outline's orientation.
    pub(super) fn reload(
        &mut self,
        outline: &Outline,
        scale: HintScales,
        units_per_em: u16,
        work: &mut WorkBudget,
    ) -> Result<()> {
        self.scales = scale;
        let source = outline.points();
        let ends = outline.contour_ends();
        let count = ends.last().map_or(0, |&end| end as usize).min(source.len());
        charge(work, 4 * count + ends.len())?;
        self.points.clear();
        self.contours.clear();
        for axis in &mut self.axis {
            axis.segments.clear();
            axis.edges.clear();
        }
        let postscript = outline.orientation() == Orientation::PostScript;
        self.axis[Dimension::Horizontal.index()].major_dir = if postscript {
            Direction::Down
        } else {
            Direction::Up
        };
        self.axis[Dimension::Vertical.index()].major_dir = if postscript {
            Direction::Right
        } else {
            Direction::Left
        };
        if count == 0 {
            return Ok(());
        }
        self.points.try_reserve_exact(count)?;
        self.contours.try_reserve_exact(ends.len())?;
        let near_limit = i64::from(20 * u32::from(units_per_em) / 2048);
        let mut start = 0;
        for &end in ends {
            let end = (end as usize).min(count);
            if end <= start {
                continue;
            }
            self.contours.try_push(start).map_err(|e| e.error)?;
            for i in start..end {
                let p = source[i];
                let (x, y) = (i64::from(p.point.x), i64::from(p.point.y));
                let flags = match p.kind {
                    PointKind::On => PointFlags::EMPTY,
                    PointKind::Quadratic => PointFlags::CONIC,
                    PointKind::Cubic => PointFlags::CUBIC,
                };
                let ox = scale.x.position(x);
                let oy = scale.y.position(y);
                let point = Point {
                    flags,
                    in_dir: Direction::None,
                    out_dir: Direction::None,
                    ox,
                    oy,
                    fx: x as i16,
                    fy: y as i16,
                    x: ox,
                    y: oy,
                    next_strong: i as u32,
                    previous_strong: i as u32,
                    next: if i + 1 == end { start } else { i + 1 },
                    prev: if i == start { end - 1 } else { i - 1 },
                };
                self.points.try_push(point).map_err(|e| e.error)?;
            }
            start = end;
        }
        let points = self.points.as_mut_slice();
        find_directions(points, self.contours.as_slice(), near_limit);
        weaken_flat_points(points);
        Ok(())
    }

    /// Writes the hinted positions back to `outline`, whose points the hints
    /// were loaded from.
    pub(super) fn save(&self, outline: &mut Outline) {
        for (target, point) in outline.points_mut().iter_mut().zip(self.points.as_slice()) {
            target.point.x = point.x.0;
            target.point.y = point.y.0;
        }
    }

    /// Moves the points of each segment on an edge to the edge's position
    /// and marks them touched.
    pub(super) fn align_edge_points(
        &mut self,
        dim: Dimension,
        work: &mut WorkBudget,
    ) -> Result<()> {
        let axis = &self.axis[dim.index()];
        let points = self.points.as_mut_slice();
        for segment in axis.segments.as_slice() {
            let Some(edge) = segment.edge else {
                continue;
            };
            let position = axis.edges[edge].pos;
            let mut p = segment.first;
            loop {
                charge(work, 1)?;
                points[p].set_fitted(dim, position);
                points[p].flags.insert(dim.touch());
                if p == segment.last {
                    break;
                }
                p = points[p].next;
            }
        }
        Ok(())
    }

    /// TrueType's `IP` for the strong points: places each one not yet
    /// touched between the edges around it, or beyond the outermost ones by
    /// its original distance.
    pub(super) fn align_strong_points(
        &mut self,
        dim: Dimension,
        work: &mut WorkBudget,
    ) -> Result<()> {
        let touch = dim.touch();
        let mut edges = self.axis[dim.index()].edges.view_mut();
        let Some(&last) = edges.last() else {
            return Ok(());
        };
        let first = edges[EdgeId(0)];
        charge(work, 8 * self.points.len())?;
        for p in self.points.as_mut_slice() {
            if p.flags.intersects(touch.union(PointFlags::WEAK)) {
                continue;
            }
            let u = p.font_units(dim).0;
            let ou = p.original(dim);
            let position = if i64::from(first.fpos) - u >= 0 {
                first.pos.shifted(ou.distance_from(first.opos))
            } else if u - i64::from(last.fpos) >= 0 {
                last.pos.shifted(ou.distance_from(last.opos))
            } else {
                match enclosing(&edges, u) {
                    Ok(on) => edges[on].pos,
                    Err(after) => {
                        // The first edge is before the point and the last
                        // after it.
                        let after = after.clamp(EdgeId(1), EdgeId(edges.len() - 1));
                        let (next, before) = (edges[after], &mut edges[EdgeId(after.0 - 1)]);
                        if before.scale == HintScale::ZERO {
                            before.scale = HintScale::ratio(
                                next.pos.distance_from(before.pos).bits(),
                                i64::from(next.fpos) - i64::from(before.fpos),
                            );
                        }
                        before.pos.shifted(PixelDelta::from_bits(
                            before.scale.pixels(u - i64::from(before.fpos)),
                        ))
                    }
                }
            };
            p.set_fitted(dim, position);
            p.flags.insert(touch);
        }
        Ok(())
    }

    /// TrueType's `IUP`: interpolates each run of untouched points between
    /// the touched points around it in its contour, or shifts a contour
    /// with one touched point by that point's move.
    pub(super) fn align_weak_points(
        &mut self,
        dim: Dimension,
        work: &mut WorkBudget,
    ) -> Result<()> {
        let touch = dim.touch();
        let points = self.points.as_mut_slice();
        charge(work, 2 * points.len())?;
        for &first_point in self.contours.as_slice() {
            let end_point = points[first_point].prev;
            let touched = |p: &Point| p.flags.intersects(touch);
            let Some(first_touched) = (first_point..=end_point).find(|&p| touched(&points[p]))
            else {
                continue;
            };
            let mut last_touched = first_touched;
            for next in first_touched + 1..=end_point {
                if touched(&points[next]) {
                    interpolate(points, dim, last_touched + 1, next - 1, last_touched, next);
                    last_touched = next;
                }
            }
            if last_touched == first_touched {
                shift(points, dim, first_point, end_point, first_touched);
            } else {
                if last_touched < end_point {
                    interpolate(
                        points,
                        dim,
                        last_touched + 1,
                        end_point,
                        last_touched,
                        first_touched,
                    );
                }
                if first_touched > first_point {
                    interpolate(
                        points,
                        dim,
                        first_point,
                        first_touched - 1,
                        last_touched,
                        first_touched,
                    );
                }
            }
        }
        Ok(())
    }
}

fn link_strong(points: &mut [Point], previous: usize, next: usize) {
    // Outline contour ends bound both indices to u32.
    points[previous].next_strong = next as u32;
    points[next].previous_strong = previous as u32;
}

/// The edge at font-unit position `u` (`Ok`), or the index of the first
/// edge after it (`Err`), for a position strictly inside the edges: a linear
/// search over at most eight edges, else a binary one.
fn enclosing(edges: &EdgeSlice<'_>, u: i64) -> std::result::Result<EdgeId, EdgeId> {
    let fpos = |i: usize| i64::from(edges[EdgeId(i)].fpos);
    if edges.len() <= 8 {
        let at = (0..edges.len())
            .find(|&i| fpos(i) >= u)
            .unwrap_or(edges.len() - 1);
        return if fpos(at) == u {
            Ok(EdgeId(at))
        } else {
            Err(EdgeId(at))
        };
    }
    let (mut min, mut max) = (0, edges.len());
    while min < max {
        let mid = (min + max) >> 1;
        if u < fpos(mid) {
            max = mid;
        } else if u > fpos(mid) {
            min = mid + 1;
        } else {
            return Ok(EdgeId(mid));
        }
    }
    Err(EdgeId(min))
}

fn shift(points: &mut [Point], dim: Dimension, p1: usize, p2: usize, reference: usize) {
    let p = points[reference];
    let delta = p.fitted(dim).distance_from(p.original(dim));
    if delta.bits() != 0 {
        for p in &mut points[p1..=p2] {
            p.set_fitted(dim, p.original(dim).shifted(delta));
        }
    }
}

/// Interpolates between touched points, or applies the nearer point's shift
/// outside their span.
fn interpolate(
    points: &mut [Point],
    dim: Dimension,
    p1: usize,
    p2: usize,
    ref1: usize,
    ref2: usize,
) {
    if p1 > p2 {
        return;
    }
    let (mut a, mut b) = (points[ref1], points[ref2]);
    if a.original(dim) > b.original(dim) {
        std::mem::swap(&mut a, &mut b);
    }
    let (v1, v2) = (a.original(dim), b.original(dim));
    let (u1, u2) = (a.fitted(dim), b.fitted(dim));
    let (d1, d2) = (u1.distance_from(v1), u2.distance_from(v2));
    let scale = (v1 != v2 && u1 != u2)
        .then(|| HintScale::ratio(u2.distance_from(u1).bits(), v2.distance_from(v1).bits()));
    for p in &mut points[p1..=p2] {
        let v = p.original(dim);
        let position = if v <= v1 {
            v.shifted(d1)
        } else if v >= v2 {
            v.shifted(d2)
        } else {
            scale.map_or(u1, |scale| {
                u1.shifted(PixelDelta::from_bits(
                    scale.pixels(v.distance_from(v1).bits()),
                ))
            })
        };
        p.set_fitted(dim, position);
    }
}

/// Whether the corner of an in and an out vector is nearly straight, by
/// approximate lengths: the two arms together are less than 17/16 of the
/// hypotenuse.
fn corner_is_flat(in_x: i64, in_y: i64, out_x: i64, out_y: i64) -> bool {
    // An approximate length: the longer component plus 3/8 of the shorter.
    let length = |x: i64, y: i64| {
        let (x, y) = (x.abs(), y.abs());
        if x > y {
            x + ((3 * y) >> 3)
        } else {
            y + ((3 * x) >> 3)
        }
    };
    let d_in = length(in_x, in_y);
    let d_out = length(out_x, out_y);
    let d_hypot = length(in_x + out_x, in_y + out_y);
    d_in + d_out - d_hypot < d_hypot >> 4
}

#[cfg(test)]
mod tests {
    use super::{
        Dimension, Direction, GlyphHints, PixelPosition, Point as HintPoint, PointFlags,
        corner_is_flat, direction_of, interpolate, sort_and_quantize_widths,
    };
    use crate::outline::{Outline, Point, PointKind};
    use triergon_core::{Budget, WorkBudget};

    #[test]
    fn directions_need_a_dominant_arm() {
        assert_eq!(direction_of(0, 10), Direction::Up);
        assert_eq!(direction_of(-10, 0), Direction::Left);
        assert_eq!(direction_of(10, 0), Direction::Right);
        assert_eq!(direction_of(0, -10), Direction::Down);
        // 14 × 1 is not less than 14.
        assert_eq!(direction_of(14, 1), Direction::None);
        assert_eq!(direction_of(15, 1), Direction::Right);
    }

    #[test]
    fn widths_quantize_as_freetype_divides() {
        let widths = |values: &[i64]| {
            let mut table = crate::fixed_list::FixedList::new(0);
            for &value in values {
                table.push(value);
            }
            table
        };
        // Two close widths, as from an 'o', merge to their mean.
        let mut pair = widths(&[90, 80]);
        sort_and_quantize_widths(&mut pair, 10);
        assert_eq!(pair.as_slice(), &[85]);
        // 80 and 90 merge to 170 / 2; the next cluster starts after 200,
        // the width that ended the first, so 200 stays and 205 alone ends up
        // divided by its index plus one.
        let mut table = widths(&[90, 80, 200, 205]);
        sort_and_quantize_widths(&mut table, 10);
        assert_eq!(table.as_slice(), &[85, 200, 51]);
        let mut empty = widths(&[]);
        sort_and_quantize_widths(&mut empty, 10);
        assert_eq!(empty.as_slice(), &[0]);
    }

    #[test]
    fn interpolation_wraps_in_32_bits() {
        let mut points = [HintPoint::default(); 3];
        (points[0].x, points[0].ox) = (
            PixelPosition::from_bits(-100),
            PixelPosition::from_bits(-100),
        );
        points[1].x = PixelPosition::from_bits(i64::from(i32::MAX));
        points[2].ox = PixelPosition::from_bits(5);
        interpolate(&mut points, Dimension::Horizontal, 2, 2, 0, 1);
        // Beyond the second reference: 5 + 0x7fffffff, in 32 bits.
        assert_eq!(points[2].x.bits(), i64::from(i32::MIN) + 4);
    }

    #[test]
    fn corners_are_flat_when_one_arm_dominates() {
        assert!(corner_is_flat(100, 0, 100, 2));
        assert!(!corner_is_flat(100, 0, 0, 100));
        assert!(corner_is_flat(1000, 0, 5, 5));
    }

    #[test]
    fn reload_finds_directions_and_weak_points() {
        let budget = Budget::new(1 << 20).unwrap();
        let mut outline = Outline::new(&budget);
        outline.begin(usize::MAX);
        // A counter-clockwise (PostScript) square with a midpoint on its
        // bottom edge and a control point on its right.
        for (x, y, kind) in [
            (0, 0, PointKind::On),
            (500, 0, PointKind::On),
            (1000, 0, PointKind::On),
            (1100, 500, PointKind::Quadratic),
            (1000, 1000, PointKind::On),
            (0, 1000, PointKind::On),
        ] {
            outline.push_point(Point::new(x, y), kind).unwrap();
        }
        outline.end_contour().unwrap();
        let mut hints = GlyphHints::new(&budget);
        let mut work = WorkBudget::new(1 << 20);
        hints
            .reload(
                &outline,
                super::HintScales::new(0x2_0000, 0x1_0000),
                2048,
                &mut work,
            )
            .unwrap();
        assert_eq!(
            hints.axis[Dimension::Horizontal.index()].major_dir,
            Direction::Down
        );
        let points = hints.points.as_slice();
        assert_eq!((points[2].ox.bits(), points[2].oy.bits()), (2000, 0));
        assert_eq!(
            (points[0].in_dir, points[0].out_dir),
            (Direction::Down, Direction::Right)
        );
        // Inside the bottom segment, and a control point.
        assert!(points[1].flags.intersects(PointFlags::WEAK));
        assert!(points[3].flags.intersects(PointFlags::WEAK));
        assert!(!points[0].flags.intersects(PointFlags::WEAK));
        assert_eq!((points[5].prev, points[5].next), (4, 0));
    }
}
