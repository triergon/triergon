//! Finding a glyph's features for the latin writing system: segments along
//! a dimension, the stems and serifs they form, the edges they group into
//! and the blue zones those edges lie in.
//!
//! Translated from FreeType 2.15.0 (see `docs/provenance.md`).

use super::super::hints::{
    AxisHints, Dimension, Direction, Edge, EdgeFlags, EdgeId, EdgeSlice, GlyphHints, HintScale,
    PixelPosition, Point, PointFlags, Segment, SegmentId, SegmentSliceMut, Segments,
};
use super::{Axis, BlueFlags, Metrics, constant};
use crate::fixed::wrap32::{abs, wrap};
use crate::work::{charge, charge_pairs};
use triergon_core::{Result, WorkBudget};

#[derive(Clone, Copy, Debug)]
struct Extent {
    min_pos: i16,
    max_pos: i16,
    min_coord: i16,
    max_coord: i16,
    min_flags: PointFlags,
    max_flags: PointFlags,
    min_on_coord: i16,
    max_on_coord: i16,
}

impl Extent {
    /// The extent of one point.
    const fn at(pos: i16, coord: i16, flags: PointFlags) -> Self {
        // Without a point on the curve the span of those is empty.
        let (min_on_coord, max_on_coord) = if flags.intersects(PointFlags::CONTROL) {
            (32000, -32000)
        } else {
            (coord, coord)
        };
        Self {
            min_pos: pos,
            max_pos: pos,
            min_coord: coord,
            max_coord: coord,
            min_flags: flags,
            max_flags: flags,
            min_on_coord,
            max_on_coord,
        }
    }

    fn include(&mut self, pos: i16, coord: i16, flags: PointFlags) {
        self.min_pos = self.min_pos.min(pos);
        self.max_pos = self.max_pos.max(pos);
        if coord < self.min_coord {
            self.min_coord = coord;
            self.min_flags = flags;
        }
        if coord > self.max_coord {
            self.max_coord = coord;
            self.max_flags = flags;
        }
        if !flags.intersects(PointFlags::CONTROL) {
            self.min_on_coord = self.min_on_coord.min(coord);
            self.max_on_coord = self.max_on_coord.max(coord);
        }
    }

    /// Whether a segment spanning this extent is round: it starts or ends
    /// at a control point and its on points stay within the flat threshold.
    fn round(&self, flat_threshold: i32) -> bool {
        self.min_flags
            .union(self.max_flags)
            .intersects(PointFlags::CONTROL)
            && i32::from(self.max_on_coord) - i32::from(self.min_on_coord) < flat_threshold
    }

    fn position_segment(&self, segment: &mut Segment) {
        let (min, max) = (i32::from(self.min_pos), i32::from(self.max_pos));
        segment.pos = ((max + min) >> 1) as i16;
        segment.delta = ((max - min) >> 1) as i16;
    }

    fn close(&self, segment: &mut Segment, flat_threshold: i32) {
        self.position_segment(segment);
        if self.round(flat_threshold) {
            segment.flags.insert(EdgeFlags::ROUND);
        }
        segment.min_coord = self.min_coord;
        segment.max_coord = self.max_coord;
        // Kept to 16 bits, as every font-unit quantity here.
        segment.height = segment.max_coord.wrapping_sub(segment.min_coord);
    }
}

/// The most segments a glyph is hinted with, but one.
const MAX_SEGMENTS: usize = 1000;

/// Finds runs along the major direction and its opposite, and single points.
/// Extends each run toward its neighbours to help distinguish serifs. A
/// glyph with too many segments to hint sensibly is left without any.
pub(in super::super) fn compute_segments(
    hints: &mut GlyphHints,
    dim: Dimension,
    units_per_em: u16,
    work: &mut WorkBudget,
) -> Result<()> {
    let axis = &mut hints.axis[dim.index()];
    let points = hints.points.as_slice();
    axis.segments.clear();
    charge(work, 2 * points.len())?;
    for &contour in hints.contours.as_slice() {
        let walk = SegmentWalk {
            segments: &mut axis.segments,
            points,
            dim,
            flat_threshold: i32::from(units_per_em / 14),
            previous: None,
            current: None,
        };
        if !walk.contour(contour, axis.major_dir.axis(), work)? {
            axis.segments.clear();
            return Ok(());
        }
    }
    grow_segments(axis.segments.as_mut_slice(), points, dim);
    Ok(())
}

/// The walk along one contour that finds its segments.
struct SegmentWalk<'a> {
    segments: &'a mut Segments,
    points: &'a [Point],
    dim: Dimension,
    flat_threshold: i32,
    /// The segment last closed, and the extent another may merge with.
    previous: Option<(SegmentId, Extent)>,
    /// The open segment, the last in the list.
    current: Option<(SegmentId, Extent)>,
}

impl SegmentWalk<'_> {
    /// Walks round the contour starting at point `contour` for segments
    /// along the axis `major`. Returns whether the segments were few enough.
    fn contour(mut self, contour: usize, major: u8, work: &mut WorkBudget) -> Result<bool> {
        let start = segment_start(self.points, contour, major);
        let mut point = start;
        let mut passed = false;
        loop {
            let p = &self.points[point];
            let ignored = p.flags.intersects(PointFlags::IGNORE);
            if let Some((segment, extent)) = &mut self.current {
                let (pos, coord) = p.font_units(self.dim);
                extent.include(pos, coord, p.flags);
                if ignored || p.out_dir != self.segments[*segment].dir || point == start {
                    let closed = (*segment, *extent);
                    self.current = None;
                    self.close(closed, point);
                }
            }
            if point == start {
                if passed {
                    return Ok(true);
                }
                passed = true;
            }
            // A new segment where the out direction is the major one, or
            // at a one-point contour.
            if !ignored && self.current.is_none() && (p.out_dir.axis() == major || point == p.prev)
            {
                if self.segments.len() > MAX_SEGMENTS {
                    return Ok(false);
                }
                charge(work, 1)?;
                self.open(point)?;
            }
            point = p.next;
        }
    }

    /// Starts a segment at `point`; that of a one-point contour, without a
    /// direction, is complete.
    fn open(&mut self, point: usize) -> Result<()> {
        let p = &self.points[point];
        let (pos, coord) = p.font_units(self.dim);
        let mut segment = Segment {
            dir: p.out_dir,
            first: point,
            last: point,
            ..Segment::NEW
        };
        if point == p.prev {
            segment.pos = pos;
            (segment.min_coord, segment.max_coord) = (coord, coord);
            if p.flags.intersects(PointFlags::CONTROL) {
                segment.flags.insert(EdgeFlags::ROUND);
            }
        } else {
            let extent = Extent::at(pos, coord, p.flags);
            self.current = Some((SegmentId(self.segments.len()), extent));
        }
        self.segments.try_push(segment).map_err(|e| e.error)
    }

    /// Ends the open segment at `point`. One that starts where the previous
    /// segment ended (a spike) merges with that.
    fn close(&mut self, (segment, extent): (SegmentId, Extent), point: usize) {
        let p = &self.points[point];
        if let Some((previous, previous_extent)) = &mut self.previous
            && !p.flags.intersects(PointFlags::IGNORE)
            && self.segments[segment].first == self.segments[*previous].last
        {
            let turn = self.segments[*previous].last;
            merge_segments(
                self.segments.view_mut(),
                (*previous, previous_extent),
                (segment, extent),
                point,
                self.points[turn].in_dir == p.in_dir,
                self.flat_threshold,
            );
            self.segments.pop();
        } else {
            let closed = &mut self.segments[segment];
            closed.last = point;
            extent.close(closed, self.flat_threshold);
            self.previous = Some((segment, extent));
        }
    }
}

fn segment_start(points: &[Point], contour: usize, major_dir: u8) -> usize {
    let mut point = contour;
    let mut last = points[point].prev;
    // Starting on an edge: go back to its start.
    if !points[point].flags.intersects(PointFlags::IGNORE)
        && points[last].out_dir.axis() == major_dir
        && points[point].out_dir.axis() == major_dir
    {
        last = point;
        loop {
            point = points[point].prev;
            if points[point].out_dir.axis() != major_dir {
                point = points[point].next;
                break;
            }
            if point == last {
                break;
            }
        }
    }
    point
}

fn grow_segments(segments: &mut [Segment], points: &[Point], dim: Dimension) {
    // Grow segments by half the distance to the points beyond their ends.
    for segment in segments {
        let (first, last) = (points[segment.first], points[segment.last]);
        let along = |point: &Point| i32::from(point.font_units(dim).1);
        let (start, end) = (along(&first), along(&last));
        let direction = if start < end { 1 } else { -1 };
        let before = ((start - along(&points[first.prev])) * direction).max(0) >> 1;
        let after = ((along(&points[last.next]) - end) * direction).max(0) >> 1;
        segment.height = (i32::from(segment.height) + before + after) as i16;
    }
}

/// Merges the segment `current`, ending at `point`, into `previous`: into one
/// segment where both run in the same direction, else into the longer.
fn merge_segments(
    mut segments: SegmentSliceMut<'_>,
    (previous, previous_extent): (SegmentId, &mut Extent),
    (current, extent): (SegmentId, Extent),
    point: usize,
    same_direction: bool,
    flat_threshold: i32,
) {
    let old = *previous_extent;
    let mut merged = extent;
    merged.min_pos = old.min_pos.min(extent.min_pos);
    merged.max_pos = old.max_pos.max(extent.max_pos);
    if same_direction {
        if old.min_coord < extent.min_coord {
            merged.min_coord = old.min_coord;
            merged.min_flags = old.min_flags;
        }
        if old.max_coord > extent.max_coord {
            merged.max_coord = old.max_coord;
            merged.max_flags = old.max_flags;
        }
        merged.min_on_coord = old.min_on_coord.min(extent.min_on_coord);
        merged.max_on_coord = old.max_on_coord.max(extent.max_on_coord);
        let segment = &mut segments[previous];
        segment.last = point;
        segment.flags.remove(EdgeFlags::ROUND);
        merged.close(segment, flat_threshold);
    } else if old.max_coord.abs_diff(old.min_coord) > extent.max_coord.abs_diff(extent.min_coord) {
        // Keep the previous segment.
        (previous_extent.min_pos, previous_extent.max_pos) = (merged.min_pos, merged.max_pos);
        let segment = &mut segments[previous];
        segment.last = point;
        previous_extent.position_segment(segment);
    } else {
        // Keep the current one, in the previous one's place.
        let segment = &mut segments[current];
        segment.last = point;
        merged.close(segment, flat_threshold);
        segments[previous] = segments[current];
        *previous_extent = merged;
    }
}

/// Pairs opposing segments by overlap and distance from the standard width.
/// A rejected partner becomes a serif of the winning segment.
pub(super) fn link_segments(
    hints: &mut GlyphHints,
    dim: Dimension,
    units_per_em: u16,
    widths: &[i64],
    work: &mut WorkBudget,
) -> Result<()> {
    let axis = &mut hints.axis[dim.index()];
    let major_dir = axis.major_dir;
    let mut segments = axis.segments.view_mut();
    charge_pairs(work, segments.len(), 1, 0)?;
    let max_width = widths.last().copied().unwrap_or(0);
    let len_threshold = constant(units_per_em, 8).max(1);
    let len_score = constant(units_per_em, 6000);
    let dist_score = 3000;
    for i in (0..segments.len()).map(SegmentId) {
        if segments[i].dir != major_dir {
            continue;
        }
        for j in (0..segments.len()).map(SegmentId) {
            let (first, second) = (segments[i], segments[j]);
            let (pos1, pos2) = (i64::from(first.pos), i64::from(second.pos));
            if !first.dir.opposite(second.dir) || pos2 <= pos1 {
                continue;
            }
            // How much the two overlap along the axis.
            let min = first.min_coord.max(second.min_coord);
            let max = first.max_coord.min(second.max_coord);
            let len = i64::from(max) - i64::from(min);
            if len < len_threshold {
                continue;
            }
            let dist = pos2 - pos1;
            let dist_demerit = if max_width != 0 {
                // Multiples of the widest width, in 1/1024.
                let delta = (dist << 10) / max_width - (1 << 10);
                if delta > 10000 {
                    32000
                } else if delta > 0 {
                    delta * delta / dist_score
                } else {
                    0
                }
            } else {
                dist
            };
            let score = dist_demerit + len_score / len;
            if score < segments[i].score {
                segments[i].score = score;
                segments[i].link = Some(j);
            }
            if score < segments[j].score {
                segments[j].score = score;
                segments[j].link = Some(i);
            }
        }
    }
    for i in (0..segments.len()).map(SegmentId) {
        if let Some(link) = segments[i].link
            && segments[link].link != Some(i)
        {
            segments[i].link = None;
            segments[i].serif = segments[link].link;
        }
    }
    Ok(())
}

/// Groups nearby segments of like direction. A single-point segment can
/// join an edge of either direction.
pub(super) fn compute_edges(
    hints: &mut GlyphHints,
    dim: Dimension,
    latin: &Axis,
    top_to_bottom: bool,
    work: &mut WorkBudget,
) -> Result<()> {
    let scale = hints.scales.along(dim);
    let top_to_bottom = dim == Dimension::Vertical && top_to_bottom;
    // An edge along y is at least a pixel tall.
    let segment_length_threshold = match dim {
        Dimension::Horizontal => hints.scales.y.units(64),
        Dimension::Vertical => 0,
    };
    let segment_width_threshold = scale.units(32);
    let edge_distance_threshold = scale.units(
        scale
            .pixels(latin.stems.edge_distance_threshold)
            .min(64 / 4),
    );
    let axis = &mut hints.axis[dim.index()];
    axis.edges.clear();
    let count = axis.segments.len();
    for s in (0..count).map(SegmentId) {
        let segment = axis.segments[s];
        let height = i64::from(segment.height);
        if height < segment_length_threshold
            || i64::from(segment.delta) > segment_width_threshold
            || segment.dir == Direction::None
        {
            continue;
        }
        if segment.serif.is_some() && 2 * height < wrap(3 * segment_length_threshold) {
            continue;
        }
        charge(work, axis.edges.len() + 1)?;
        let found = axis.edges.iter().position(|e| {
            (i64::from(segment.pos) - i64::from(e.fpos)).abs() < edge_distance_threshold
                && e.dir == segment.dir
        });
        match found {
            None => start_edge(axis, s, scale, top_to_bottom)?,
            Some(e) => add_to_edge(axis.segments.view_mut(), &mut axis.edges[EdgeId(e)], s),
        }
    }
    // One-point segments without a direction join an edge near them.
    for s in (0..count).map(SegmentId) {
        let segment = axis.segments[s];
        if segment.dir != Direction::None {
            continue;
        }
        charge(work, axis.edges.len() + 1)?;
        let found = axis.edges.iter().position(|e| {
            (i64::from(segment.pos) - i64::from(e.fpos)).abs() < edge_distance_threshold
        });
        if let Some(e) = found {
            add_to_edge(axis.segments.view_mut(), &mut axis.edges[EdgeId(e)], s);
        }
    }
    edge_properties(axis.segments.view_mut(), axis.edges.view_mut(), work)
}

/// Derives each edge's links, serifs and roundness from its segments.
/// Ignores links to segments that were left out of the edge groups.
pub(in super::super) fn edge_properties(
    mut segments: SegmentSliceMut<'_>,
    mut edges: EdgeSlice<'_>,
    work: &mut WorkBudget,
) -> Result<()> {
    for (e, edge) in (0..edges.len()).map(EdgeId).zip(edges.iter()) {
        let mut s = edge.first;
        loop {
            segments[s].edge = Some(e);
            s = segments[s].edge_next.unwrap_or(edge.first);
            if s == edge.first {
                break;
            }
        }
    }
    charge(work, segments.len())?;
    for e in (0..edges.len()).map(EdgeId) {
        let (mut round, mut straight) = (0, 0);
        let mut s = edges[e].first;
        loop {
            let segment = segments[s];
            if segment.flags.contains(EdgeFlags::ROUND) {
                round += 1;
            } else {
                straight += 1;
            }
            // A serif segment's link is ignored.
            let serif = segment
                .serif
                .filter(|&serif| segments[serif].edge.is_some_and(|other| other != e));
            let link = segment.link.filter(|&link| segments[link].edge.is_some());
            if let Some(other) = serif.or(link) {
                let current = if serif.is_some() {
                    edges[e].serif
                } else {
                    edges[e].link
                };
                // The nearer of the edge found so far and the other
                // segment's edge.
                let target = match current {
                    Some(found) => {
                        let edge_delta =
                            (i64::from(edges[e].fpos) - i64::from(edges[found].fpos)).abs();
                        let seg_delta =
                            (i64::from(segment.pos) - i64::from(segments[other].pos)).abs();
                        if seg_delta < edge_delta {
                            segments[other].edge
                        } else {
                            Some(found)
                        }
                    }
                    None => segments[other].edge,
                };
                if serif.is_some() {
                    edges[e].serif = target;
                    if let Some(target) = target {
                        edges[target].flags.insert(EdgeFlags::SERIF);
                    }
                } else {
                    edges[e].link = target;
                }
            }
            s = segment.edge_next.unwrap_or(edges[e].first);
            if s == edges[e].first {
                break;
            }
        }
        edges[e].flags = if round > 0 && round >= straight {
            EdgeFlags::ROUND
        } else {
            EdgeFlags::EMPTY
        };
        // Serifs give way to links.
        if edges[e].serif.is_some() && edges[e].link.is_some() {
            edges[e].serif = None;
        }
    }
    Ok(())
}

/// Starts an edge of segment `s` alone, placed in order by the segment's
/// position and direction, at the segment's position scaled by `scale`.
pub(in super::super) fn start_edge(
    axis: &mut AxisHints,
    s: SegmentId,
    scale: HintScale,
    top_to_bottom: bool,
) -> Result<()> {
    let segment = axis.segments[s];
    let at = axis.new_edge(segment.pos, segment.dir, top_to_bottom)?;
    let opos = scale.position(i64::from(segment.pos));
    axis.edges[at] = Edge {
        fpos: segment.pos,
        opos,
        pos: opos,
        dir: segment.dir,
        first: s,
        last: s,
        ..Edge::default()
    };
    axis.segments[s].edge_next = Some(s);
    Ok(())
}

pub(in super::super) fn add_to_edge(
    mut segments: SegmentSliceMut<'_>,
    edge: &mut Edge,
    s: SegmentId,
) {
    segments[s].edge_next = Some(edge.first);
    segments[edge.last].edge_next = Some(s);
    edge.last = s;
}

pub(super) fn detect_features(
    hints: &mut GlyphHints,
    dim: Dimension,
    metrics: &Metrics,
    top_to_bottom: bool,
    work: &mut WorkBudget,
) -> Result<()> {
    let latin = &metrics.axis[dim.index()];
    compute_segments(hints, dim, metrics.units_per_em, work)?;
    let widths = latin.stems.widths.as_slice();
    link_segments(hints, dim, metrics.units_per_em, widths, work)?;
    compute_edges(hints, dim, latin, top_to_bottom, work)
}

/// Gives each horizontal edge the active blue zone edge nearest it within
/// 1/40 em (at most half a pixel): the reference, or for a round edge
/// beyond it the overshoot. Top zones take edges against the major
/// direction, bottom zones edges along it, and neutral zones both.
pub(super) fn compute_blue_edges(
    hints: &mut GlyphHints,
    metrics: &Metrics,
    work: &mut WorkBudget,
) -> Result<()> {
    let latin = &metrics.axis[Dimension::Vertical.index()];
    let scale = latin.scale;
    let axis = &mut hints.axis[Dimension::Vertical.index()];
    let major_dir = axis.major_dir;
    charge(work, axis.edges.len() * (latin.blues.len() + 1))?;
    for edge in axis.edges.iter_mut() {
        if edge.flags.contains(EdgeFlags::NO_BLUE) {
            continue;
        }
        let mut best_dist = scale
            .pixels(i64::from(metrics.units_per_em / 40))
            .min(64 / 2);
        let mut best: Option<(PixelPosition, bool)> = None;
        let fpos = i64::from(edge.fpos);
        for zone in latin.blues.as_slice() {
            if !zone.flags.intersects(BlueFlags::ACTIVE) {
                continue;
            }
            let top = zone
                .flags
                .intersects(BlueFlags::TOP.union(BlueFlags::SUB_TOP));
            let neutral = zone.flags.intersects(BlueFlags::NEUTRAL);
            let major = edge.dir == major_dir;
            if top == major && !neutral {
                continue;
            }
            let dist = scale.pixels(abs(fpos - zone.reference.org.units()));
            if dist < best_dist {
                best_dist = dist;
                best = Some((zone.reference.fit, neutral));
            }
            // The overshoot, for a round edge beyond the reference.
            if edge.flags.contains(EdgeFlags::ROUND) && dist != 0 && !neutral {
                let under = fpos < zone.reference.org.units();
                if top != under {
                    let dist = scale.pixels(abs(fpos - zone.shoot.org.units()));
                    if dist < best_dist {
                        best_dist = dist;
                        best = Some((zone.shoot.fit, neutral));
                    }
                }
            }
        }
        if let Some((fit, neutral)) = best {
            edge.blue_edge = Some(fit);
            if neutral {
                edge.flags.insert(EdgeFlags::NEUTRAL);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::super::hints::{
        BluePosition, Dimension, Direction, Edge, EdgeFlags, GlyphHints, HintScale, HintScales,
        PixelPosition, Segment,
    };
    use super::super::{Axis, Blue, BlueFlags, Metrics};
    use super::{compute_blue_edges, compute_edges, compute_segments, link_segments};
    use crate::outline::{Outline, Point, PointKind};
    use triergon_core::{Budget, WorkBudget};

    const UNITS_PER_EM: u16 = 2048;
    const ON: PointKind = PointKind::On;
    const OFF: PointKind = PointKind::Quadratic;
    /// One 26.6 unit per font unit.
    const ONE: i64 = 0x1_0000;

    fn work() -> WorkBudget {
        WorkBudget::new(1 << 20)
    }

    /// The hints of `contours` with the segments of vertical stems found.
    fn segmented(contours: &[&[(i32, i32, PointKind)]]) -> GlyphHints {
        let budget = Budget::new(1 << 22).unwrap();
        let mut outline = Outline::new(&budget);
        outline.begin(usize::MAX);
        for contour in contours {
            for &(x, y, kind) in *contour {
                outline.push_point(Point::new(x, y), kind).unwrap();
            }
            outline.end_contour().unwrap();
        }
        let mut hints = GlyphHints::new(&budget);
        let scales = HintScales::new(ONE, ONE);
        hints
            .reload(&outline, scales, UNITS_PER_EM, &mut work())
            .unwrap();
        compute_segments(&mut hints, Dimension::Horizontal, UNITS_PER_EM, &mut work()).unwrap();
        hints
    }

    fn segments(hints: &GlyphHints) -> &[Segment] {
        hints.axis[Dimension::Horizontal.index()]
            .segments
            .as_slice()
    }

    /// Each segment's direction, first and last point, position and height.
    fn runs(hints: &GlyphHints) -> Vec<(Direction, usize, usize, i16, i16)> {
        segments(hints)
            .iter()
            .map(|s| (s.dir, s.first, s.last, s.pos, s.height))
            .collect()
    }

    #[test]
    fn a_box_has_a_segment_per_side_and_a_lone_point_one_without_direction() {
        let hints = segmented(&[
            &[(0, 0, ON), (300, 0, ON), (300, 900, ON), (0, 900, ON)],
            &[(150, 400, ON)],
            &[(160, 400, OFF)],
        ]);
        assert_eq!(
            runs(&hints),
            [
                (Direction::Up, 1, 2, 300, 900),
                (Direction::Down, 3, 0, 0, 900),
                (Direction::None, 4, 4, 150, 0),
                (Direction::None, 5, 5, 160, 0),
            ]
        );
        let round: Vec<_> = segments(&hints)
            .iter()
            .map(|s| s.flags.contains(EdgeFlags::ROUND))
            .collect();
        assert_eq!(round, [false, false, false, true]);
    }

    #[test]
    fn a_segment_ending_in_a_control_point_is_round_unless_it_is_long() {
        // The right side runs from (300, 200) up to a control point; its
        // on-curve points are `flat` units apart, against a threshold of
        // 2048 / 14 = 146.
        let round = |flat: i32| {
            let hints = segmented(&[&[
                (0, 0, ON),
                (300, 200, ON),
                (300, 200 + flat, ON),
                (300, 600, OFF),
                (0, 600, ON),
            ]]);
            let right = segments(&hints).iter().find(|s| s.pos == 300);
            right.unwrap().flags.contains(EdgeFlags::ROUND)
        };
        assert!(round(145));
        assert!(!round(146));
    }

    #[test]
    fn a_spike_merges_with_the_segment_it_turns_back_from() {
        // Up the right side and back down part of it: the longer run up
        // stays, ending where the way back does. Its height grows by half
        // of what the outline goes on along it, here nothing.
        let hints = segmented(&[&[
            (0, 0, ON),
            (300, 0, ON),
            (300, 900, ON),
            (300, 400, ON),
            (0, 400, ON),
        ]]);
        assert_eq!(
            runs(&hints),
            [
                (Direction::Up, 1, 3, 300, 900),
                (Direction::Down, 4, 0, 0, 400)
            ]
        );
        // The way back is the longer: it takes the place of the way up.
        let hints = segmented(&[&[
            (0, 0, ON),
            (300, 0, ON),
            (300, 400, ON),
            (300, -500, ON),
            (0, -500, ON),
        ]]);
        assert_eq!(
            runs(&hints)[0],
            (Direction::Down, 2, 3, 300, 900),
            "{:?}",
            runs(&hints)
        );
    }

    #[test]
    fn a_glyph_of_more_than_1001_segments_has_none() {
        // A comb: two segments a tooth, and one more for each side it is
        // closed by.
        let comb = |teeth: i32| {
            let mut points = Vec::new();
            for x in (0..teeth).map(|tooth| 50 * tooth) {
                points.extend([(x, 0, ON), (x, 500, ON), (x + 25, 500, ON), (x + 25, 0, ON)]);
            }
            segments(&segmented(&[&points])).len()
        };
        assert_eq!(comb(500), 1000);
        assert_eq!(comb(501), 0);
    }

    /// The link and serif `link_segments` gives each vertical segment
    /// `(dir, pos, min_coord, max_coord)`, up being the major direction.
    fn linked(
        segments: &[(Direction, i16, i16, i16)],
        widths: &[i64],
    ) -> Vec<(Option<usize>, Option<usize>)> {
        let budget = Budget::new(1 << 20).unwrap();
        let mut hints = GlyphHints::new(&budget);
        let dim = Dimension::Horizontal;
        hints.axis[dim.index()].major_dir = Direction::Up;
        for &(dir, pos, min_coord, max_coord) in segments {
            let segment = Segment {
                dir,
                pos,
                min_coord,
                max_coord,
                ..Segment::NEW
            };
            hints.axis[dim.index()].segments.try_push(segment).unwrap();
        }
        link_segments(&mut hints, dim, UNITS_PER_EM, widths, &mut work()).unwrap();
        self::segments(&hints)
            .iter()
            .map(|s| (s.link.map(|link| link.0), s.serif.map(|serif| serif.0)))
            .collect()
    }

    #[test]
    fn segments_link_to_the_partner_of_the_best_score_and_the_loser_is_a_serif() {
        let (up, down) = (Direction::Up, Direction::Down);
        // The second up segment is nearer the down one.
        assert_eq!(
            linked(
                &[(up, 100, 0, 500), (up, 300, 0, 500), (down, 400, 0, 500)],
                &[]
            ),
            [(None, Some(1)), (Some(2), None), (Some(1), None)]
        );
        // An overlap under 8/2048 em is none, nor is a partner on the wrong
        // side.
        assert_eq!(
            linked(&[(up, 100, 0, 500), (down, 200, 493, 900)], &[]),
            [(None, None); 2]
        );
        assert_eq!(
            linked(&[(up, 200, 0, 500), (down, 100, 0, 500)], &[]),
            [(None, None); 2]
        );
        // A partner 40 units away over 100 against one 100 away over 800.
        // The scores are the distance plus 6000 by the overlap: 100 and 107.
        // With a standard width of 100 neither distance costs anything: 60
        // and 7.
        let near_or_long = [(up, 0, 0, 800), (down, 40, 0, 100), (down, 100, 0, 800)];
        assert_eq!(linked(&near_or_long, &[])[0], (Some(1), None));
        assert_eq!(linked(&near_or_long, &[100])[0], (Some(2), None));
    }

    /// The edges of `contours` for a standard width whose edges are 10 units
    /// or more apart.
    fn edged(contours: &[&[(i32, i32, PointKind)]]) -> GlyphHints {
        let mut hints = segmented(contours);
        let mut axis = Axis::EMPTY;
        axis.stems.edge_distance_threshold = 10;
        let dim = Dimension::Horizontal;
        link_segments(&mut hints, dim, UNITS_PER_EM, &[], &mut work()).unwrap();
        compute_edges(&mut hints, dim, &axis, false, &mut work()).unwrap();
        hints
    }

    #[test]
    fn near_segments_share_an_edge_and_lone_points_join_one() {
        // The right side steps 9 units out half way up. A lone point 9
        // units from the left side joins its edge, one 10 units away does
        // not.
        let hints = edged(&[
            &[
                (0, 0, ON),
                (300, 0, ON),
                (300, 400, ON),
                (309, 480, ON),
                (309, 900, ON),
                (0, 900, ON),
            ],
            &[(9, 400, ON)],
            &[(10, 400, ON)],
        ]);
        let edges = hints.axis[Dimension::Horizontal.index()].edges.as_slice();
        let found: Vec<_> = edges
            .iter()
            .map(|e| (e.fpos, e.dir, e.link.map(|link| link.0)))
            .collect();
        assert_eq!(
            found,
            [(0, Direction::Down, Some(1)), (300, Direction::Up, Some(0))]
        );
        let of_segments: Vec<_> = segments(&hints)
            .iter()
            .map(|s| (s.pos, s.edge.map(|e| e.0)))
            .collect();
        assert_eq!(
            of_segments,
            [
                (300, Some(1)),
                (309, Some(1)),
                (0, Some(0)),
                (9, Some(0)),
                (10, None)
            ]
        );
    }

    #[test]
    fn a_segment_under_a_pixel_long_makes_no_edge() {
        let sides = |height: i32| {
            let hints = edged(&[&[(0, 0, ON), (300, 0, ON), (300, height, ON), (0, height, ON)]]);
            hints.axis[Dimension::Horizontal.index()].edges.len()
        };
        assert_eq!((sides(63), sides(64)), (0, 2));
    }

    #[test]
    fn edges_take_the_nearest_blue_zone_edge_of_their_side() {
        let budget = Budget::new(1 << 20).unwrap();
        let position = |org: i64, fit: i64| BluePosition {
            fit: PixelPosition::from_bits(fit),
            ..BluePosition::new(org)
        };
        let zone = |reference, shoot, flags: BlueFlags| Blue {
            reference,
            shoot,
            flags: flags.union(BlueFlags::ACTIVE),
            ..Blue::default()
        };
        let mut metrics = Metrics {
            style: 0,
            units_per_em: UNITS_PER_EM,
            axis: [Axis::EMPTY; 2],
            digits_have_same_width: false,
        };
        let vertical = &mut metrics.axis[Dimension::Vertical.index()];
        vertical.scale = HintScale::from_bits(ONE);
        vertical.blues.push(zone(
            position(1000, 1024),
            position(1020, 1056),
            BlueFlags::TOP,
        ));
        vertical
            .blues
            .push(zone(position(0, 0), position(-20, -32), BlueFlags::EMPTY));
        vertical.blues.push(zone(
            position(500, 512),
            position(500, 512),
            BlueFlags::NEUTRAL,
        ));
        vertical.blues.push(Blue {
            flags: BlueFlags::TOP,
            ..zone(position(700, 704), position(700, 704), BlueFlags::EMPTY)
        });
        let (major, minor) = (Direction::Right, Direction::Left);
        let (flat, round) = (EdgeFlags::EMPTY, EdgeFlags::ROUND);
        // Half a pixel, 32 units, is the nearest an edge must be.
        for (fpos, dir, flags, expected) in [
            (1015, minor, flat, Some(1024)),
            (1015, minor, round, Some(1056)),
            (985, minor, round, Some(1024)),
            (1015, major, flat, None),
            (1015, minor, EdgeFlags::NO_BLUE, None),
            (969, minor, flat, Some(1024)),
            (968, minor, flat, None),
            (-15, major, round, Some(-32)),
            (-15, major, flat, Some(0)),
            (-15, minor, round, None),
            (510, major, round, Some(512)),
            (510, minor, round, Some(512)),
            // The zone is not active.
            (700, minor, flat, None),
        ] {
            let mut hints = GlyphHints::new(&budget);
            let axis = &mut hints.axis[Dimension::Vertical.index()];
            axis.major_dir = major;
            let edge = Edge {
                fpos,
                dir,
                flags,
                ..Edge::default()
            };
            axis.edges.try_push(edge).unwrap();
            compute_blue_edges(&mut hints, &metrics, &mut work()).unwrap();
            let edge = hints.axis[Dimension::Vertical.index()].edges[super::EdgeId(0)];
            assert_eq!(
                edge.blue_edge.map(PixelPosition::bits),
                expected,
                "{fpos} {dir:?} {flags:?}"
            );
            assert_eq!(
                edge.flags.contains(EdgeFlags::NEUTRAL),
                expected == Some(512)
            );
        }
    }
}
