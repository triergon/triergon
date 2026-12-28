//! The segments and edges the auto-hinters find along each dimension.
//! Translated from FreeType 2.15.0 (see `docs/provenance.md`).

use super::units::{HintScale, PixelDelta, PixelPosition};
use super::{Dimension, Direction};
use crate::fixed::wrap32::abs;
use triergon_core::{Budget, BudgetVec, Result};

/// Properties shared by an edge and the segments that form it.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default)]
pub(in crate::autofit) struct EdgeFlags(u8);

impl EdgeFlags {
    pub(in crate::autofit) const EMPTY: Self = Self(0);
    pub(in crate::autofit) const ROUND: Self = Self(1 << 0);
    pub(in crate::autofit) const SERIF: Self = Self(1 << 1);
    const DONE: Self = Self(1 << 2);
    /// Aligned to a neutral blue zone.
    pub(in crate::autofit) const NEUTRAL: Self = Self(1 << 3);
    /// Not to be aligned to a blue zone.
    pub(in crate::autofit) const NO_BLUE: Self = Self(1 << 4);

    #[inline]
    pub(in crate::autofit) const fn contains(self, flag: Self) -> bool {
        self.0 & flag.0 != 0
    }

    #[inline]
    pub(in crate::autofit) fn insert(&mut self, flag: Self) {
        self.0 |= flag.0;
    }

    #[inline]
    pub(in crate::autofit) fn remove(&mut self, flag: Self) {
        self.0 &= !flag.0;
    }
}

#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::autofit) struct SegmentId(pub(in crate::autofit) usize);

#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::autofit) struct EdgeId(pub(in crate::autofit) usize);

impl EdgeId {
    pub(in crate::autofit) const fn next(self) -> Self {
        Self(self.0 + 1)
    }

    pub(in crate::autofit) fn before(self) -> impl DoubleEndedIterator<Item = Self> {
        (0..self.0).map(Self)
    }

    pub(in crate::autofit) fn until(self, end: Self) -> impl Iterator<Item = Self> {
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

#[repr(transparent)]
#[derive(Debug)]
pub(in crate::autofit) struct Records<S, I>(S, std::marker::PhantomData<I>);

impl<T, I> Records<BudgetVec<T>, I> {
    fn new(budget: &Budget) -> Self {
        Self(BudgetVec::new(budget), std::marker::PhantomData)
    }

    pub(in crate::autofit) fn view(&self) -> Records<&[T], I> {
        Records(self.as_slice(), std::marker::PhantomData)
    }

    pub(in crate::autofit) fn view_mut(&mut self) -> Records<&mut [T], I> {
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
pub(in crate::autofit) type EdgeSlice<'a> = Records<&'a mut [Edge], EdgeId>;
pub(in crate::autofit) type Segments = Records<BudgetVec<Segment>, SegmentId>;
pub(in crate::autofit) type SegmentSlice<'a> = Records<&'a [Segment], SegmentId>;
pub(in crate::autofit) type SegmentSliceMut<'a> = Records<&'a mut [Segment], SegmentId>;

impl SegmentSliceMut<'_> {
    pub(in crate::autofit) fn view(&self) -> SegmentSlice<'_> {
        Records(&*self.0, std::marker::PhantomData)
    }
}

impl<'a> SegmentSlice<'a> {
    /// The segments of the edge whose first is `first`, in the edge's order.
    pub(in crate::autofit) fn of_edge(
        &self,
        first: SegmentId,
    ) -> impl Iterator<Item = &'a Segment> + use<'a> {
        let segments = self.0;
        let after = move |s: &SegmentId| segments[s.0].edge_next.filter(|&next| next != first);
        std::iter::successors(Some(first), after).map(move |s| &segments[s.0])
    }
}

/// Places a blue edge and identifies any unfitted partner. Outside CJK a
/// neutral edge gives way to a partner that is blue too.
#[inline]
pub(in crate::autofit) fn place_blue<const CJK: bool>(
    edges: &mut EdgeSlice<'_>,
    edge: EdgeId,
) -> Option<(EdgeId, Option<EdgeId>)> {
    if edges[edge].is_done() {
        return None;
    }
    let link = edges[edge].link;
    if !CJK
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
    edges[blued].finish();
    Some((blued, opposite.filter(|&id| edges[id].blue_edge.is_none())))
}

/// Keeps the three vertical stems of an m evenly spaced when they began that
/// way. CJK requires adjacent linked edges and measures spacing in 32 bits.
#[inline]
pub(in crate::autofit) fn balance_three_stems<const CJK: bool>(
    edges: &mut EdgeSlice<'_>,
    dim: Dimension,
) {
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
    edges[last].finish();
    if let Some(linked) = linked {
        edges[linked].finish();
    }
}

/// Consecutive points aligned along one dimension.
#[derive(Clone, Copy, Debug)]
pub(in crate::autofit) struct Segment {
    pub(in crate::autofit) flags: EdgeFlags,
    pub(in crate::autofit) dir: Direction,
    /// The position across the segment, in font units.
    pub(in crate::autofit) pos: i16,
    /// Half its spread in position.
    pub(in crate::autofit) delta: i16,
    pub(in crate::autofit) min_coord: i16,
    pub(in crate::autofit) max_coord: i16,
    pub(in crate::autofit) height: i16,
    pub(in crate::autofit) edge: Option<EdgeId>,
    /// The next segment of the same edge, circularly.
    pub(in crate::autofit) edge_next: Option<SegmentId>,
    /// The segment it forms a stem with.
    pub(in crate::autofit) link: Option<SegmentId>,
    /// The primary segment of a serif.
    pub(in crate::autofit) serif: Option<SegmentId>,
    pub(in crate::autofit) score: i64,
    /// How far it overlaps the segment it links to, along the dimension;
    /// only the CJK writing system's linking keeps it.
    pub(in crate::autofit) len: i64,
    pub(in crate::autofit) first: usize,
    pub(in crate::autofit) last: usize,
}

impl Segment {
    /// A new segment: unlinked, with the score a link has to beat.
    pub(in crate::autofit) const NEW: Self = Self {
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

/// An edge: segments at about the same position.
#[derive(Clone, Copy, Debug, Default)]
pub(in crate::autofit) struct Edge {
    /// The position in font units.
    pub(in crate::autofit) fpos: i16,
    /// The scaled position before hinting.
    pub(in crate::autofit) opos: PixelPosition,
    /// The hinted position.
    pub(in crate::autofit) pos: PixelPosition,
    pub(in crate::autofit) flags: EdgeFlags,
    pub(in crate::autofit) dir: Direction,
    /// The scale to the next edge, computed when first needed.
    pub(in crate::autofit) scale: HintScale,
    /// The fitted position of the blue zone edge it aligns to.
    pub(in crate::autofit) blue_edge: Option<PixelPosition>,
    pub(in crate::autofit) link: Option<EdgeId>,
    pub(in crate::autofit) serif: Option<EdgeId>,
    pub(in crate::autofit) first: SegmentId,
    pub(in crate::autofit) last: SegmentId,
}

impl Edge {
    /// Whether it has its hinted position.
    #[inline]
    pub(in crate::autofit) const fn is_done(&self) -> bool {
        self.flags.contains(EdgeFlags::DONE)
    }

    #[inline]
    pub(in crate::autofit) fn finish(&mut self) {
        self.flags.insert(EdgeFlags::DONE);
    }
}

#[derive(Debug)]
pub(in crate::autofit) struct AxisHints {
    pub(in crate::autofit) segments: Segments,
    /// Sorted by position, ascending, or descending for vertical edges of
    /// scripts hinted top to bottom.
    pub(in crate::autofit) edges: Edges,
    /// The direction of the outline's outer contours along the dimension.
    pub(in crate::autofit) major_dir: Direction,
}

impl AxisHints {
    pub(super) fn new(budget: &Budget) -> Self {
        Self {
            segments: Segments::new(budget),
            edges: Edges::new(budget),
            major_dir: Direction::None,
        }
    }

    /// Inserts a slot in position order, with minor directions before major
    /// directions at equal positions.
    pub(in crate::autofit) fn new_edge(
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
