//! The accent adjustments of the latin writing system: characters the
//! adjustment database lists have their tildes stretched and aligned to the
//! pixel grid, the blue zones of their base kept off their diacritics, and
//! their diacritics kept a pixel away from the base after hinting.
//!
//! The adjustments work on whole contours: the database assumes one
//! enclosing contour for the base glyph and one for each diacritic. Their
//! positions and heights wrap in 32 bits, as they do in FreeType on 32-bit
//! ARMv7, and a contour of one or two points keeps `i32::MAX` and
//! `i32::MIN` as its lowest and highest points.
//!
//! Translated from FreeType 2.15.0 (see `docs/provenance.md`).

use super::super::hints::{
    Dimension, EdgeFlags, GlyphHints, PixelDelta, PixelPosition, Point, PointFlags,
};
use super::super::tables::ADJUSTMENTS;
use super::{Blue, BlueFlags, Metrics, analysis};
use crate::fixed::wrap32::{self, pix_round, wrap};
use crate::work::charge;
use triergon_core::{Result, WorkBudget};

/// The flags of an entry in the adjustment database.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in super::super) struct Adjustment(u16);

impl Adjustment {
    /// Push the topmost contour up, clear of the rest.
    pub(super) const UP: Self = Self(0x01);
    /// Push the bottommost contour down.
    pub(super) const DOWN: Self = Self(0x02);
    /// Push the contour below the topmost one up, with it.
    pub(super) const UP2: Self = Self(0x04);
    /// Push the contour above the bottommost one down, with it.
    pub(super) const DOWN2: Self = Self(0x08);
    /// The topmost contour is a tilde.
    pub(super) const TILDE_TOP: Self = Self(0x10);
    pub(super) const TILDE_BOTTOM: Self = Self(0x20);
    /// The contour below the topmost one is a tilde.
    pub(super) const TILDE_TOP2: Self = Self(0x40);
    pub(super) const TILDE_BOTTOM2: Self = Self(0x80);
    /// Ignore diacritics on top of a capital letter for blue zones.
    pub(super) const IGNORE_CAPITAL_TOP: Self = Self(0x100);
    pub(super) const IGNORE_CAPITAL_BOTTOM: Self = Self(0x200);
    pub(super) const IGNORE_SMALL_TOP: Self = Self(0x400);
    pub(super) const IGNORE_SMALL_BOTTOM: Self = Self(0x800);
    /// Adjust whatever the diacritic's height.
    pub(super) const NO_HEIGHT_CHECK: Self = Self(0x1000);
    const EMPTY: Self = Self(0);

    const fn intersects(self, flags: Self) -> bool {
        self.0 & flags.0 != 0
    }
}

/// The flags of `code`, by binary search over the database in FreeType's
/// order, which is not sorted throughout (so that a few code points are
/// never found).
pub(in super::super) fn adjustment(code: u32) -> Adjustment {
    crate::read::bsearch(ADJUSTMENTS.len(), |index| ADJUSTMENTS[index].0.cmp(&code))
        .map_or(Adjustment::EMPTY, |index| Adjustment(ADJUSTMENTS[index].1))
}

/// Prepares the vertical hinting: tildes stretched and aligned, horizontal
/// edges found, and blue zones kept off diacritics as `adjustment` asks.
/// Returns the limit on a diacritic's height for the separation after
/// hinting.
pub(super) fn prepare(
    hints: &mut GlyphHints,
    metrics: &Metrics,
    adjustment: Adjustment,
    top_to_bottom: bool,
    work: &mut WorkBudget,
) -> Result<i64> {
    fit_tildes(hints, adjustment, work)?;
    analysis::detect_features(hints, Dimension::Vertical, metrics, top_to_bottom, work)?;
    if adjustment == Adjustment::EMPTY {
        return Ok(0);
    }
    let capital = base_glyph_blues(metrics, BlueFlags::TOP, BlueFlags::BOTTOM);
    let small = base_glyph_blues(metrics, BlueFlags::ADJUSTMENT, BlueFlags::BOTTOM_SMALL);
    for (zones, top, bottom) in [
        (
            capital,
            Adjustment::IGNORE_CAPITAL_TOP,
            Adjustment::IGNORE_CAPITAL_BOTTOM,
        ),
        (
            small,
            Adjustment::IGNORE_SMALL_TOP,
            Adjustment::IGNORE_SMALL_BOTTOM,
        ),
    ] {
        if let Some(zones) = zones {
            let (top, bottom) = (adjustment.intersects(top), adjustment.intersects(bottom));
            keep_blues_off(hints, &zones, top, bottom);
        }
    }
    if adjustment.intersects(Adjustment::NO_HEIGHT_CHECK) {
        return Ok(0);
    }
    // A heuristic height an accent stays under: 2/3 of the small letters'
    // zone, else half the capitals', else 0.4 em.
    Ok(match (small, capital) {
        (Some(small), _) => wrap(2 * small.height()) / 3,
        (_, Some(capital)) => capital.height() / 2,
        _ => metrics
            .scales()
            .y
            .pixels(i64::from(metrics.units_per_em) * 4 / 10),
    })
}

/// Stretches and aligns the contours `adjustment` says are tildes.
fn fit_tildes(hints: &mut GlyphHints, adjustment: Adjustment, work: &mut WorkBudget) -> Result<()> {
    // Inner tildes first.
    let tildes = [
        (Side::Top, true, Adjustment::TILDE_TOP2),
        (Side::Bottom, true, Adjustment::TILDE_BOTTOM2),
        (Side::Top, false, Adjustment::TILDE_TOP),
        (Side::Bottom, false, Adjustment::TILDE_BOTTOM),
    ];
    let wanted = |(.., flag): &(Side, bool, Adjustment)| adjustment.intersects(*flag);
    // A glyph without contours has no tilde.
    if hints.contours.is_empty() || !tildes.iter().any(wanted) {
        return Ok(());
    }
    compute_vertical_extrema(hints, work)?;
    for (side, inner, _) in tildes.into_iter().filter(wanted) {
        let contour = side.outermost(hints, inner);
        let top = side == Side::Top;
        let stretch = stretch_tilde(hints, contour, top);
        let align = align_tilde(hints, contour, top);
        if inner {
            let (limit, _) = side.extrema(hints, contour);
            move_contours(hints, side, limit, wrap(stretch + side.outward(align)));
        }
    }
    Ok(())
}

/// Marks the edges above (below) the base glyph of `zones` by more than about
/// 14% of its height and a quarter pixel to take no blue zone.
fn keep_blues_off(hints: &mut GlyphHints, zones: &BaseZones, top: bool, bottom: bool) {
    let height = zones.height();
    let above = wrap(zones.top.shoot.cur.bits() + height / 7 + 16);
    let below = wrap(zones.bottom.shoot.cur.bits() - height / 7 - 16);
    let axis = &mut hints.axis[Dimension::Vertical.index()];
    for edge in axis.edges.iter_mut() {
        let pos = edge.pos.bits();
        if top && pos > above || bottom && pos < below {
            edge.flags.insert(EdgeFlags::NO_BLUE);
        }
    }
}

/// The blue zones a base glyph's top and bottom are fitted to.
#[derive(Clone, Copy)]
struct BaseZones {
    top: Blue,
    bottom: Blue,
}

impl BaseZones {
    fn height(&self) -> i64 {
        self.top
            .shoot
            .cur
            .distance_from(self.bottom.shoot.cur)
            .bits()
    }
}

/// The first active blue zones with the flags `top` and `bottom`, those of
/// the capital or the small letters, if both are found.
fn base_glyph_blues(metrics: &Metrics, top: BlueFlags, bottom: BlueFlags) -> Option<BaseZones> {
    let blues = metrics.axis[Dimension::Vertical.index()].blues.as_slice();
    let find = |f: BlueFlags| {
        let f = f.union(BlueFlags::ACTIVE);
        blues.iter().find(|b| b.flags.contains(f)).copied()
    };
    Some(BaseZones {
        top: find(top)?,
        bottom: find(bottom)?,
    })
}

/// Each contour's lowest and highest point; contours of one or two points
/// keep `i32::MAX` and `i32::MIN`.
fn compute_vertical_extrema(hints: &mut GlyphHints, work: &mut WorkBudget) -> Result<()> {
    let count = hints.contours.len();
    charge(work, hints.points.len() + count)?;
    hints.y_extents.clear();
    hints
        .y_extents
        .try_resize(count, PixelPosition::EMPTY_EXTENT)?;
    let points = hints.points.as_slice();
    for (c, &first) in hints.contours.as_slice().iter().enumerate() {
        if points[points[first].next].next == first {
            continue;
        }
        let (min, max) = &mut hints.y_extents[c];
        for point in &points[contour_range(points, first)] {
            *min = (*min).min(point.y);
            *max = (*max).max(point.y);
        }
    }
    Ok(())
}

/// The extrema of contour `c`, as last computed.
fn extrema(hints: &GlyphHints, c: usize) -> (i64, i64) {
    let (min, max) = hints.y_extents[c];
    (min.bits(), max.bits())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Top,
    Bottom,
}

impl Side {
    fn outward(self, delta: i64) -> i64 {
        match self {
            Self::Top => delta,
            Self::Bottom => -delta,
        }
    }

    fn beyond(self, y: i64, limit: i64) -> bool {
        match self {
            Self::Top => y > limit,
            Self::Bottom => y < limit,
        }
    }

    /// The extrema towards and away from the base of the glyph.
    fn extrema(self, hints: &GlyphHints, contour: usize) -> (i64, i64) {
        let (min, max) = extrema(hints, contour);
        match self {
            Self::Top => (min, max),
            Self::Bottom => (max, min),
        }
    }

    /// The contour reaching farthest from the base, or the farthest of the
    /// contours that extend inward past that one.
    fn outermost(self, hints: &GlyphHints, second: bool) -> usize {
        let count = hints.contours.len();
        if second && count < 3 {
            return 0;
        }
        let (mut best_inner, mut best_outer) = match self {
            Self::Top => (wrap32::MAX, wrap32::MIN),
            Self::Bottom => (wrap32::MIN, wrap32::MAX),
        };
        let exclude = second.then(|| {
            let first = self.outermost(hints, false);
            (first, self.extrema(hints, first).0)
        });
        let mut best = 0;
        for c in 0..count {
            let (inner, outer) = self.extrema(hints, c);
            if let Some((first, limit)) = exclude
                && (c == first || !self.beyond(limit, inner))
            {
                continue;
            }
            if self.beyond(outer, best_outer)
                || (!second && outer == best_outer && self.beyond(inner, best_inner))
            {
                (best, best_inner, best_outer) = (c, inner, outer);
            }
        }
        best
    }
}

fn contour_range(points: &[Point], first: usize) -> std::ops::RangeInclusive<usize> {
    first..=points[first].prev
}

/// Moves every point of contour `c` up by `by`, wrapping in 32 bits.
fn move_contour(hints: &mut GlyphHints, c: usize, by: i64) {
    let points = hints.points.as_mut_slice();
    let range = contour_range(points, hints.contours[c]);
    for point in &mut points[range] {
        point.y = point.y.shifted(PixelDelta::from_bits(by));
    }
}

fn move_contours(hints: &mut GlyphHints, side: Side, limit: i64, delta: i64) {
    for c in 0..hints.contours.len() {
        let (inner, outer) = side.extrema(hints, c);
        if side.beyond(outer, inner) && side.beyond(inner, limit) {
            move_contour(hints, c, side.outward(delta));
        }
    }
}

/// Marks the points of the contours at or above (below) `tilde`'s bottom so
/// that hinting leaves them: kept out of segments, and the points on the
/// curve touched vertically.
fn touch_contours(hints: &mut GlyphHints, tilde: usize, top: bool) {
    let limit = extrema(hints, tilde).0;
    for c in 0..hints.contours.len() {
        let (min, max) = extrema(hints, c);
        if min < max && (if top { min >= limit } else { max <= limit }) {
            let first = hints.contours[c];
            let points = hints.points.as_mut_slice();
            let range = contour_range(points, first);
            for point in &mut points[range] {
                point.flags.insert(PointFlags::IGNORE);
                if !point.flags.intersects(PointFlags::CONTROL) {
                    point.flags.insert(PointFlags::TOUCH_Y);
                }
            }
        }
    }
}

/// Stretches the tilde contour so that its wiggle (the smallest distance of
/// a round on-curve extremum from the far side, at least an eighth of the
/// height) spans more than a pixel, and protects it and the contours beyond
/// it from hinting. Returns how much taller it got.
///
/// As in FreeType, the scaling multiplies and divides in 32 bits, wrapping
/// where it overflows, and a contour of one or two points measures from its
/// `i32::MAX` minimum to its `i32::MIN` maximum (a height of 1).
fn stretch_tilde(hints: &mut GlyphHints, tilde: usize, top: bool) -> i64 {
    let (min_y, max_y) = extrema(hints, tilde);
    if min_y == max_y {
        return 0;
    }
    let height = wrap(max_y - min_y);
    let extremum_threshold = height / 8;
    let first = hints.contours[tilde];
    let points = hints.points.as_slice();
    let control = |p: usize| points[p].flags.intersects(PointFlags::CONTROL);
    let mut measurement: Option<i64> = None;
    for p in contour_range(points, first) {
        let (prev, next, y) = (points[p].prev, points[p].next, points[p].y.bits());
        if !control(p)
            && points[prev].y.bits() == y
            && points[next].y.bits() == y
            && y != min_y
            && y != max_y
            && control(prev)
            && control(next)
        {
            // A candidate: the on points around it must both be above or
            // both below.
            let (mut prev_on, mut next_on) = (prev, next);
            while control(prev_on) {
                prev_on = points[prev_on].prev;
            }
            while control(next_on) {
                next_on = points[next_on].next;
            }
            let found = if points[next_on].y.bits() > y && points[prev_on].y.bits() > y {
                Some(wrap(y - min_y))
            } else if points[next_on].y.bits() < y && points[prev_on].y.bits() < y {
                Some(wrap(max_y - y))
            } else {
                None
            };
            if let Some(found) = found.filter(|&m| m >= extremum_threshold)
                && measurement.is_none_or(|m| found < m)
            {
                measurement = Some(found);
            }
        }
    }
    touch_contours(hints, tilde, top);
    let target_height = wrap(measurement.unwrap_or(0) + 64);
    if height >= target_height {
        return 0;
    }
    // Scale the diacritic about its far side.
    let base = if top { min_y } else { max_y };
    let points = hints.points.as_mut_slice();
    let range = contour_range(points, first);
    for point in &mut points[range] {
        // `height` is not zero: the extrema differ in 32 bits. ARMv7 divides
        // `i32::MIN` by -1 to `i32::MIN`, as the wrap does.
        let scaled = wrap(wrap(point.y.bits() - base) * target_height);
        point.y = PixelPosition::from_bits(scaled / height + base);
    }
    wrap(target_height - height)
}

/// Moves the tilde contour so that its bottom (top) is on a pixel, or its
/// centre for a tilde under three pixels tall. Returns the move.
fn align_tilde(hints: &mut GlyphHints, tilde: usize, top: bool) -> i64 {
    let first = hints.contours[tilde];
    let points = hints.points.as_slice();
    let (mut min_y, mut max_y) = (points[first].y.bits(), points[first].y.bits());
    for point in &points[contour_range(points, first)] {
        min_y = min_y.min(point.y.bits());
        max_y = max_y.max(point.y.bits());
    }
    let height = wrap(max_y - min_y);
    let centring = if height < 64 * 3 {
        wrap(pix_round(height) - height) / 2
    } else {
        0
    };
    let delta = wrap(if top {
        pix_round(min_y) - min_y + centring
    } else {
        pix_round(max_y) - max_y - centring
    });
    move_contour(hints, tilde, delta);
    delta
}

/// Whether contour `c` overlaps the horizontal extent of the other contours
/// of three or more points.
fn overlaps_horizontally(hints: &GlyphHints, c: usize) -> bool {
    let points = hints.points.as_slice();
    let (mut own_min, mut own_max) = (wrap32::MAX, wrap32::MIN);
    let (mut other_min, mut other_max) = (wrap32::MAX, wrap32::MIN);
    for (i, &first) in hints.contours.as_slice().iter().enumerate() {
        if points[points[first].next].next == first {
            continue;
        }
        let (min, max) = if i == c {
            (&mut own_min, &mut own_max)
        } else {
            (&mut other_min, &mut other_max)
        };
        for point in &points[contour_range(points, first)] {
            *min = (*min).min(point.x.bits());
            *max = (*max).max(point.x.bits());
        }
    }
    (other_min <= own_max && own_max <= other_max)
        || (other_min <= own_min && own_min <= other_max)
        || (own_max >= other_max && own_min <= other_min)
}

/// Separates diacritics from their base after the vertical hinting: a
/// diacritic above (below) its base that overlaps it horizontally and is no
/// taller than `accent_height_limit` moves until a pixel separates it from
/// the contours below (above), with every contour in its range or beyond
/// it; a tilde whose bottom then lands on a pixel is re-centred.
pub(super) fn separate_vertically(
    hints: &mut GlyphHints,
    adjustment: Adjustment,
    accent_height_limit: i64,
    work: &mut WorkBudget,
) -> Result<()> {
    let has = |flags| adjustment.intersects(flags);
    let contours = hints.contours.len();
    let sides = [
        Separation {
            side: Side::Top,
            outer: has(Adjustment::UP),
            inner: has(Adjustment::UP2),
            tilde: has(Adjustment::TILDE_TOP),
            tilde2: has(Adjustment::TILDE_TOP2),
        },
        Separation {
            side: Side::Bottom,
            outer: has(Adjustment::DOWN),
            inner: has(Adjustment::DOWN2),
            tilde: has(Adjustment::TILDE_BOTTOM),
            tilde2: has(Adjustment::TILDE_BOTTOM2),
        },
    ];
    let wanted = |s: &Separation| s.outer && contours >= 2 || s.inner && contours >= 3;
    if sides.iter().any(wanted) {
        compute_vertical_extrema(hints, work)?;
    }
    for separation in sides.into_iter().filter(wanted) {
        if !separate_side(hints, separation, accent_height_limit) {
            break;
        }
    }
    Ok(())
}

/// What to move on one side of the base.
#[derive(Clone, Copy)]
struct Separation {
    side: Side,
    /// The outermost contour.
    outer: bool,
    /// The one before it, with it.
    inner: bool,
    /// The outermost contour is a tilde.
    tilde: bool,
    /// The one before it is.
    tilde2: bool,
}

/// Moves the diacritics of one side. Returns whether they are ones to move.
fn separate_side(hints: &mut GlyphHints, separation: Separation, accent_height_limit: i64) -> bool {
    let Separation {
        side,
        outer,
        inner,
        tilde,
        tilde2,
    } = separation;
    let accent = side.outermost(hints, inner);
    if !overlaps_horizontally(hints, accent) {
        return false;
    }
    let (base, tip) = side.extrema(hints, accent);
    let height = wrap(side.outward(tip - base));
    if height > accent_height_limit {
        return false;
    }
    // The least gap, under a pixel, between the accent and its base.
    let mut gap = 64;
    for c in (0..hints.contours.len()).filter(|&c| c != accent) {
        let (near, far) = side.extrema(hints, c);
        let distance = wrap(side.outward(base - far));
        if distance < gap && side.beyond(base, near) {
            gap = distance;
        }
    }
    let offset = wrap(64 - gap);
    let mut centring = 0;
    if tilde || tilde2 {
        let contour = if outer || tilde2 {
            accent
        } else {
            side.outermost(hints, false)
        };
        let (tilde_min, tilde_max) = extrema(hints, contour);
        let tilde_height = wrap(tilde_max - tilde_min);
        let mut pos = wrap(base + side.outward(offset));
        if inner && tilde {
            pos = wrap(pos + side.outward(height));
        }
        if pos % 64 == 0 && tilde_height < 3 * 64 {
            centring = wrap(pix_round(tilde_height) - tilde_height) / 2;
        }
    }
    let calculated = if outer && tilde || inner && tilde2 {
        wrap(offset + centring)
    } else {
        offset
    };
    // A delta of 2/64 pixel allows for rounding.
    if calculated != 0 && calculated >= -2 && (calculated <= 66 || offset <= 66) {
        let limit = wrap(base - side.outward(height / 8));
        move_contours(hints, side, limit, offset);
        if inner && tilde {
            move_contours(hints, side, wrap(limit + side.outward(height)), centring);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::super::super::hints::{GlyphHints, PixelPosition, Point};
    use super::{Side, adjustment, compute_vertical_extrema, stretch_tilde};
    use triergon_core::{Budget, WorkBudget};

    /// Hints of closed contours with the given y coordinates, all on the
    /// curve, with their vertical extrema computed.
    fn hints(budget: &Budget, contours: &[&[i64]]) -> GlyphHints {
        let mut hints = GlyphHints::new(budget);
        for ys in contours {
            let start = hints.points.len();
            let end = start + ys.len();
            hints.contours.try_push(start).unwrap();
            for (i, &y) in (start..).zip(ys.iter()) {
                let point = Point {
                    y: PixelPosition::from_bits(y),
                    next: if i + 1 == end { start } else { i + 1 },
                    prev: if i == start { end - 1 } else { i - 1 },
                    ..Point::default()
                };
                hints.points.try_push(point).unwrap();
            }
        }
        compute_vertical_extrema(&mut hints, &mut WorkBudget::new(1 << 20)).unwrap();
        hints
    }

    #[test]
    fn short_contours_keep_32_bit_sentinels() {
        let budget = Budget::new(1 << 20).unwrap();
        let min = i64::from(i32::MIN);
        // A contour of two points, then a flat one on `i32::MIN`.
        let hints = hints(&budget, &[&[0, 10], &[min, min, min]]);
        assert_eq!(super::extrema(&hints, 0), (i64::from(i32::MAX), min));
        assert_eq!(super::extrema(&hints, 1), (min, min));
        // The flat contour ties with the initial `i32::MIN` maximum and is
        // not taken; the first contour stays the highest.
        assert_eq!(Side::Top.outermost(&hints, false), 0);
    }

    #[test]
    fn a_tilde_stretch_wraps_in_32_bits() {
        let budget = Budget::new(1 << 20).unwrap();
        // A tilde of two points measures from `i32::MAX` to `i32::MIN`, a
        // height of 1, and stretches to 64: each y becomes
        // (y - `i32::MAX`) × 64 + `i32::MAX`, in 32 bits.
        let mut hints = hints(&budget, &[&[0, 10]]);
        assert_eq!(stretch_tilde(&mut hints, 0, true), 63);
        let ys: Vec<i64> = hints.points.iter().map(|p| p.y.bits()).collect();
        assert_eq!(ys, [-2_147_483_585, -2_147_482_945]);
    }

    #[test]
    fn the_database_is_searched_in_freetypes_order() {
        // `!` and `?` need no height check.
        assert_eq!(adjustment(0x21).0, 0x1001);
        assert_eq!(adjustment(0x3F).0, 0x1001);
        // `Q` is listed out of order, before `?`, and never found.
        assert_eq!(adjustment(0x51).0, 0);
        assert_eq!(adjustment(0x69).0, 0x01);
        assert_eq!(adjustment(0x20).0, 0);
        assert_eq!(adjustment(0xF_FFFF).0, 0);
    }
}
