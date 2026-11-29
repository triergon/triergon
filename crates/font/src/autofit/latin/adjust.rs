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

    const fn union(self, flags: Self) -> Self {
        Self(self.0 | flags.0)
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
    let has = |flags| adjustment.intersects(flags);
    let tilde = Adjustment::TILDE_TOP
        .union(Adjustment::TILDE_BOTTOM)
        .union(Adjustment::TILDE_TOP2)
        .union(Adjustment::TILDE_BOTTOM2);
    // A glyph without contours has no tilde: the contour searches would
    // return a contour 0 it lacks. FreeType hints only outlines with points,
    // and so with contours.
    if has(tilde) && !hints.contours.is_empty() {
        compute_vertical_extrema(hints, work)?;
        // Inner tildes first.
        for (side, inner, flag) in [
            (Side::Top, true, Adjustment::TILDE_TOP2),
            (Side::Bottom, true, Adjustment::TILDE_BOTTOM2),
            (Side::Top, false, Adjustment::TILDE_TOP),
            (Side::Bottom, false, Adjustment::TILDE_BOTTOM),
        ] {
            if has(flag) {
                let contour = side.outermost(hints, inner);
                let top = side == Side::Top;
                let stretch = stretch_tilde(hints, contour, top);
                let align = align_tilde(hints, contour, top);
                if inner {
                    let (limit, _) = side.extrema(hints, contour);
                    move_contours(hints, side, limit, wrap(stretch + side.outward(align)));
                }
            }
        }
    }
    analysis::detect_features(hints, Dimension::Vertical, metrics, top_to_bottom, work)?;
    let (mut capital, mut small) = ((None, None), (None, None));
    let mut accent_height_limit = 0;
    if adjustment != Adjustment::EMPTY {
        capital = base_glyph_blues(metrics, true);
        small = base_glyph_blues(metrics, false);
        if !has(Adjustment::NO_HEIGHT_CHECK) {
            // A heuristic height an accent stays under: 2/3 of the small
            // letters' zone, else half the capitals', else 0.4 em.
            accent_height_limit = match (small, capital) {
                ((Some(top), Some(bottom)), _) => {
                    wrap(2 * top.shoot.cur.distance_from(bottom.shoot.cur).bits()) / 3
                }
                (_, (Some(top), Some(bottom))) => {
                    top.shoot.cur.distance_from(bottom.shoot.cur).bits() / 2
                }
                _ => metrics
                    .scales()
                    .y
                    .pixels(i64::from(metrics.units_per_em) * 4 / 10),
            };
        }
    }
    for ((top, bottom), ignore_top, ignore_bottom) in [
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
        let (Some(top), Some(bottom)) = (top, bottom) else {
            continue;
        };
        // Above or below the base by more than about 14% of its height
        // and a quarter pixel, edges take no blue zone.
        let height = top.shoot.cur.distance_from(bottom.shoot.cur).bits();
        let axis = &mut hints.axis[Dimension::Vertical.index()];
        if has(ignore_top) {
            let limit = wrap(top.shoot.cur.bits() + height / 7 + 16);
            for e in axis.edges.iter_mut().filter(|e| e.pos.bits() > limit) {
                e.flags.insert(EdgeFlags::NO_BLUE);
            }
        }
        if has(ignore_bottom) {
            let limit = wrap(bottom.shoot.cur.bits() - height / 7 - 16);
            for e in axis.edges.iter_mut().filter(|e| e.pos.bits() < limit) {
                e.flags.insert(EdgeFlags::NO_BLUE);
            }
        }
    }
    Ok(accent_height_limit)
}

/// The first active top and bottom blue zones of capital (else small)
/// letters.
fn base_glyph_blues(metrics: &Metrics, capital: bool) -> (Option<Blue>, Option<Blue>) {
    let (top, bottom) = if capital {
        (BlueFlags::TOP, BlueFlags::BOTTOM)
    } else {
        (BlueFlags::ADJUSTMENT, BlueFlags::BOTTOM_SMALL)
    };
    let blues = metrics.axis[Dimension::Vertical.index()].blues.as_slice();
    let find = |f: BlueFlags| {
        let f = f.union(BlueFlags::ACTIVE);
        blues.iter().find(|b| b.flags.contains(f)).copied()
    };
    (find(top), find(bottom))
}

/// Each contour's lowest and highest point; contours of one or two points
/// keep `i32::MAX` and `i32::MIN`.
fn compute_vertical_extrema(hints: &mut GlyphHints, work: &mut WorkBudget) -> Result<()> {
    let count = hints.contours.len();
    charge(work, hints.points.len() + count)?;
    hints.y_minima.clear();
    hints.y_maxima.clear();
    hints.y_minima.try_resize(count, wrap32::MAX)?;
    hints.y_maxima.try_resize(count, wrap32::MIN)?;
    let points = hints.points.as_slice();
    for (c, &first) in hints.contours.as_slice().iter().enumerate() {
        if points[points[first].next].next == first {
            continue;
        }
        let (mut min, mut max) = (wrap32::MAX, wrap32::MIN);
        for point in &points[contour_range(points, first)] {
            min = min.min(point.y.bits());
            max = max.max(point.y.bits());
        }
        hints.y_minima[c] = min;
        hints.y_maxima[c] = max;
    }
    Ok(())
}

/// The extrema of contour `c`, as last computed.
fn extrema(hints: &GlyphHints, c: usize) -> (i64, i64) {
    (hints.y_minima[c], hints.y_maxima[c])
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
    let limit = hints.y_minima[tilde];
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
        (
            Side::Top,
            Adjustment::UP,
            Adjustment::UP2,
            Adjustment::TILDE_TOP,
            Adjustment::TILDE_TOP2,
        ),
        (
            Side::Bottom,
            Adjustment::DOWN,
            Adjustment::DOWN2,
            Adjustment::TILDE_BOTTOM,
            Adjustment::TILDE_BOTTOM2,
        ),
    ];
    let wanted = |outer, inner| has(outer) && contours >= 2 || has(inner) && contours >= 3;
    if sides
        .iter()
        .any(|&(_, outer, inner, _, _)| wanted(outer, inner))
    {
        compute_vertical_extrema(hints, work)?;
    }
    for (side, outer, inner, tilde, tilde2) in sides {
        if wanted(outer, inner)
            && !separate_side(
                hints,
                side,
                has(outer),
                has(inner),
                (has(tilde), has(tilde2)),
                accent_height_limit,
            )
        {
            break;
        }
    }
    Ok(())
}

fn separate_side(
    hints: &mut GlyphHints,
    side: Side,
    outer: bool,
    inner: bool,
    (tilde, tilde2): (bool, bool),
    accent_height_limit: i64,
) -> bool {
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
        assert_eq!(hints.y_minima.as_slice(), [i64::from(i32::MAX), min]);
        assert_eq!(hints.y_maxima.as_slice(), [min, min]);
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
