//! Grid-fitting a glyph with the latin writing system, as FreeType's
//! default load runs it: stems are adjusted to whole pixels, without
//! snapping to standard widths and without the light, monochrome and LCD
//! modes' variations.
//!
//! Translated from FreeType 2.15.0 (see `docs/provenance.md`).

use super::super::hints::{
    Dimension, EdgeFlags, EdgeId, EdgeSlice, GlyphHints, PixelDelta, PixelPosition, Point,
    SegmentSlice, balance_three_stems, place_blue,
};
use super::super::style::CoverageEntry;
use super::super::tables::{SCRIPTS, STYLES};
use super::adjust;
use super::{Axis, Metrics, analysis};
use crate::fixed::wrap32::{abs, mul_div, pix_round, wrap};
use crate::work::charge_pairs;
use triergon_core::{Result, WorkBudget};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) enum Scope {
    Outline,
    /// Fits only the vertical edges needed for the horizontal advance.
    Advance,
}

#[derive(Clone, Copy, Debug)]
pub(in super::super) struct Glyph {
    pub(in super::super) coverage: CoverageEntry,
    pub(in super::super) adjustment: super::Adjustment,
    pub(in super::super) ppem: u16,
    /// Whether the face is italic, which turns horizontal hinting off.
    pub(in super::super) italic: bool,
}

/// Fits x before y, skipping x for italics. Accent adjustments bracket
/// vertical fitting so only base characters use blue zones and diacritics
/// stay a pixel from their bases. Advance-only fitting reads unscaled serifs.
pub(in super::super) fn apply(
    hints: &mut GlyphHints,
    metrics: &Metrics,
    glyph: Glyph,
    scope: Scope,
    work: &mut WorkBudget,
) -> Result<()> {
    let script = &SCRIPTS[STYLES[metrics.style].script];
    let horizontal = !glyph.italic;
    if horizontal {
        analysis::detect_features(
            hints,
            Dimension::Horizontal,
            metrics,
            script.top_to_bottom,
            work,
        )?;
    }
    if scope == Scope::Advance {
        if horizontal {
            hint_edges(
                hints,
                Dimension::Horizontal,
                metrics,
                glyph.ppem,
                script.top_to_bottom,
                SerifExtent::FontUnits,
                work,
            )?;
        }
        return Ok(());
    }
    let accent_height_limit =
        adjust::prepare(hints, metrics, glyph.adjustment, script.top_to_bottom, work)?;
    if !glyph.coverage.is_nonbase() {
        analysis::compute_blue_edges(hints, metrics, work)?;
    }
    for dim in Dimension::BOTH {
        if dim == Dimension::Horizontal && !horizontal {
            continue;
        }
        let extent = if horizontal && dim == Dimension::Vertical {
            SerifExtent::Scaled
        } else {
            SerifExtent::FontUnits
        };
        hint_edges(
            hints,
            dim,
            metrics,
            glyph.ppem,
            script.top_to_bottom,
            extent,
            work,
        )?;
        hints.align_edge_points(dim, work)?;
        hints.align_strong_points(dim, work)?;
        hints.align_weak_points(dim, work)?;
        if dim == Dimension::Vertical {
            adjust::separate_vertically(hints, glyph.adjustment, accent_height_limit, work)?;
        }
    }
    Ok(())
}

/// What decides the fitted width of a stem along one dimension.
#[derive(Clone, Copy)]
struct Stems<'a> {
    axis: &'a Axis,
    dim: Dimension,
    ppem: u16,
}

impl Stems<'_> {
    /// Quantizes `width`, the distance of an edge with the flags `stem` from
    /// one with the flags `base` that fitting moved by `base_delta`: extra-light
    /// widths and short vertical serifs stay. At small sizes the stem absorbs
    /// part of its base edge's move. A width of `i32::MIN` stays negative when
    /// made positive.
    fn fitted(
        &self,
        width: PixelDelta,
        base_delta: PixelDelta,
        base: EdgeFlags,
        stem: EdgeFlags,
    ) -> PixelDelta {
        if self.axis.extra_light {
            return width;
        }
        let (width, base_delta) = (width.bits(), base_delta.bits());
        let mut dist = abs(width);
        let vertical = self.dim == Dimension::Vertical;
        if !(stem.contains(EdgeFlags::SERIF) && vertical && dist < 3 * 64) {
            if base.contains(EdgeFlags::ROUND) {
                if dist < 80 {
                    dist = 64;
                }
            } else if dist < 56 {
                dist = 56;
            }
            if !self.axis.stems.widths.is_empty() {
                let standard = self.axis.standard_scaled.bits();
                if abs(dist - standard) < 40 {
                    dist = standard.max(48);
                } else if dist < 3 * 64 {
                    let kept = match dist & 63 {
                        10..32 => 10,
                        32..54 => 54,
                        fraction => fraction,
                    };
                    dist = wrap((dist & !63) + kept);
                } else {
                    // Rounding both the stem's start and its length can move
                    // its end far at small sizes: take back part of the
                    // start's move when both go the same way.
                    let same_way = (width > 0 && base_delta > 0) || (width < 0 && base_delta < 0);
                    let taken_back = match i64::from(self.ppem) {
                        _ if !same_way => 0,
                        ..10 => abs(base_delta),
                        ppem @ 10..30 => abs(wrap(base_delta * (30 - ppem)) / 20),
                        _ => 0,
                    };
                    dist = wrap((dist - taken_back + 32) & !63);
                }
            }
        }
        PixelDelta::from_bits(if width < 0 { -dist } else { dist })
    }
}

/// Where a stem of `width` under 1.5 pixels centres nearest `center`: between
/// pixels up to a pixel wide, else off centre.
fn stem_center(center: i64, width: i64) -> i64 {
    let (below, above) = if width <= 64 { (32, 32) } else { (38, 26) };
    let pos = pix_round(center);
    wrap(
        if abs(center - (pos - below)) < abs(center - (pos + above)) {
            pos - below
        } else {
            pos + above
        },
    )
}

#[derive(Clone, Copy)]
enum SerifExtent {
    FontUnits,
    Scaled,
}

struct Fitter<'a> {
    edges: EdgeSlice<'a>,
    segments: SegmentSlice<'a>,
    points: &'a [Point],
    serif_extent: SerifExtent,
    stems: Stems<'a>,
}

impl Fitter<'_> {
    fn align_linked(&mut self, base: EdgeId, stem: EdgeId) {
        let (base_edge, stem_edge) = (self.edges[base], self.edges[stem]);
        let dist = stem_edge.opos.distance_from(base_edge.opos);
        let base_delta = base_edge.pos.distance_from(base_edge.opos);
        let fitted = self
            .stems
            .fitted(dist, base_delta, base_edge.flags, stem_edge.flags);
        self.edges[stem].pos = base_edge.pos.shifted(fitted);
    }

    /// The fitted stem width between two edges, taking the first as unmoved.
    fn width(&self, from: EdgeId, to: EdgeId) -> PixelDelta {
        let (a, b) = (self.edges[from], self.edges[to]);
        let width = b.opos.distance_from(a.opos);
        self.stems.fitted(width, PixelDelta::ZERO, a.flags, b.flags)
    }

    /// The first and last segments' x extent. Fitting y after x reads the
    /// original pixel coordinates, as the x interpolation left them.
    fn extent(&self, e: EdgeId) -> (i64, i64) {
        let edge = self.edges[e];
        let ends = [self.segments[edge.first], self.segments[edge.last]];
        let x = |index: usize| match self.serif_extent {
            SerifExtent::FontUnits => i64::from(self.points[index].fx),
            SerifExtent::Scaled => self.points[index].ox.bits(),
        };
        ends.iter()
            .flat_map(|s| [x(s.first), x(s.last)])
            .fold((i64::MAX, i64::MIN), |(min, max), v| {
                (min.min(v), max.max(v))
            })
    }

    /// Places blue edges and fits their opposite edges at the stem width.
    #[inline]
    fn align_blues(&mut self, anchor: &mut Option<EdgeId>) {
        for e in (0..self.edges.len()).map(EdgeId) {
            let Some((blued, opposite)) = place_blue::<false>(&mut self.edges, e) else {
                continue;
            };
            if let Some(other) = opposite {
                self.align_linked(blued, other);
                self.edges[other].finish();
            }
            if anchor.is_none() {
                *anchor = Some(e);
            }
        }
    }

    /// Fits stems in edge order around the first fitted edge.
    #[inline]
    fn fit_stems(&mut self, anchor: &mut Option<EdgeId>, top_to_bottom: bool) {
        for e in (0..self.edges.len()).map(EdgeId) {
            if self.edges[e].is_done() {
                continue;
            }
            let Some(link) = self.edges[e].link else {
                continue;
            };
            if self.edges[link].blue_edge.is_some() {
                // FreeType does not expect this.
                self.align_linked(link, e);
                self.edges[e].finish();
                continue;
            }
            let Some(anchor) = *anchor else {
                self.fit_first_stem(e, link);
                self.edges[e].finish();
                *anchor = Some(e);
                continue;
            };
            self.fit_stem(e, link, anchor);
            self.edges[e].finish();
            self.edges[link].finish();
            if let Some(previous) = e.before().next_back() {
                let (pos, previous) = (self.edges[e].pos, self.edges[previous].pos);
                let crossed = if top_to_bottom {
                    pos > previous
                } else {
                    pos < previous
                };
                // Unless the stem would (almost, by 1/4 pixel) disappear.
                if crossed && abs(self.edges[link].pos.distance_from(previous).bits()) > 16 {
                    self.edges[e].pos = previous;
                }
            }
        }
    }

    /// Fits the stem between `e` and `link` where it is.
    fn fit_first_stem(&mut self, e: EdgeId, link: EdgeId) {
        let edge = self.edges[e];
        let original = self.edges[link].opos.distance_from(edge.opos).bits();
        let width = self.width(e, link).bits();
        self.edges[e].pos = if width < 96 {
            let center = stem_center(wrap(edge.opos.bits() + (original >> 1)), width);
            PixelPosition::from_bits(center - width / 2)
        } else {
            edge.opos.rounded()
        };
        self.align_linked(e, link);
    }

    /// Fits the stem between `e` and `link`, moved as `anchor` was.
    fn fit_stem(&mut self, e: EdgeId, link: EdgeId, anchor: EdgeId) {
        let (edge, other, anchor) = (self.edges[e], self.edges[link], self.edges[anchor]);
        let original = other.opos.distance_from(edge.opos).bits();
        let width = self.width(e, link).bits();
        let from_anchor = edge.opos.distance_from(anchor.opos);
        let start = anchor.pos.shifted(from_anchor).bits();
        let center = wrap(start + (original >> 1));
        if other.is_done() {
            self.edges[e].pos = other.pos.shifted(PixelDelta::from_bits(-width));
        } else if width < 96 {
            let center = stem_center(center, width);
            self.edges[e].pos = PixelPosition::from_bits(center - width / 2);
            self.edges[link].pos = PixelPosition::from_bits(center + width / 2);
        } else {
            // Round the end that moves the centre less, keeping the width.
            let by_start = pix_round(start);
            let by_end = wrap(pix_round(start + original) - width);
            let moved = |pos: i64| abs(pos + (width >> 1) - center);
            let pos = PixelPosition::from_bits(if moved(by_start) < moved(by_end) {
                by_start
            } else {
                by_end
            });
            self.edges[e].pos = pos;
            self.edges[link].pos = pos.shifted(PixelDelta::from_bits(width));
        }
    }

    /// Follows the stem for a nearby serif and places standalone edges.
    #[inline]
    fn fit_remaining(&mut self, mut anchor: Option<EdgeId>) {
        // Serifs and single edges. None of them has a link, so FreeType's
        // checks against crossing a neighbour never apply here.
        for e in (0..self.edges.len()).map(EdgeId) {
            let edge = self.edges[e];
            if edge.is_done() {
                continue;
            }
            // The base of a serif, and how far it is from it.
            let serif = edge.serif.map(|base| {
                let distance = self.edges[base].opos.distance_from(edge.opos).bits();
                (base, distance)
            });
            // Not a real serif if an edge between the two overlaps them, such
            // as an accent near its base.
            if let Some((base, distance)) = serif
                && abs(distance) < 64 + 32
            {
                let (bottom, top) = if distance < 0 { (base, e) } else { (e, base) };
                if self.overlapped(bottom, top) {
                    continue;
                }
            }
            self.edges[e].pos = if let Some((base, distance)) = serif
                && abs(distance) < 64 + 16
            {
                // A serif within 1.25 pixels of its base follows it.
                let base = self.edges[base];
                base.pos.shifted(edge.opos.distance_from(base.opos))
            } else if let Some(anchor) = anchor {
                self.interpolated(e, anchor)
            } else {
                anchor = Some(e);
                edge.opos.rounded()
            };
            self.edges[e].finish();
        }
    }

    /// Whether an edge between `bottom` and `top` overlaps the extent of both.
    fn overlapped(&self, bottom: EdgeId, top: EdgeId) -> bool {
        let (top_min, top_max) = self.extent(top);
        let (bottom_min, bottom_max) = self.extent(bottom);
        let (min, max) = (top_min.min(bottom_min), top_max.max(bottom_max));
        bottom.next().until(top).any(|between| {
            let (e_min, e_max) = self.extent(between);
            !((e_min < min && e_max < min) || (e_min > max && e_max > max))
        })
    }

    /// The position of `e` between the fitted edges around it, or without one
    /// on either side from `anchor`, in half pixels.
    fn interpolated(&self, e: EdgeId, anchor: EdgeId) -> PixelPosition {
        let opos = self.edges[e].opos;
        let done = |i: &EdgeId| self.edges[*i].is_done();
        let before = e.before().rev().find(done);
        let after = e.next().until(EdgeId(self.edges.len())).find(done);
        let (Some(before), Some(after)) = (before, after) else {
            let anchor = self.edges[anchor];
            let distance = (opos.bits() - anchor.opos.bits() + 16) & !31;
            return PixelPosition::from_bits(anchor.pos.bits() + distance);
        };
        let (before, after) = (self.edges[before], self.edges[after]);
        if after.opos == before.opos {
            return before.pos;
        }
        before.pos.shifted(PixelDelta::from_bits(mul_div(
            opos.distance_from(before.opos).bits(),
            after.pos.distance_from(before.pos).bits(),
            after.opos.distance_from(before.opos).bits(),
        )))
    }
}

/// Blue zones anchor stems before serif and standalone edges are fitted.
fn hint_edges(
    hints: &mut GlyphHints,
    dim: Dimension,
    metrics: &Metrics,
    ppem: u16,
    top_to_bottom: bool,
    serif_extent: SerifExtent,
    work: &mut WorkBudget,
) -> Result<()> {
    let axis_hints = &mut hints.axis[dim.index()];
    let count = axis_hints.edges.len();
    charge_pairs(work, count, 1, 1)?;
    let mut fit = Fitter {
        edges: axis_hints.edges.view_mut(),
        segments: axis_hints.segments.view(),
        points: hints.points.as_slice(),
        serif_extent,
        stems: Stems {
            axis: &metrics.axis[dim.index()],
            dim,
            ppem,
        },
    };
    let mut anchor = None;
    if dim == Dimension::Vertical {
        fit.align_blues(&mut anchor);
    }
    fit.fit_stems(&mut anchor, dim == Dimension::Vertical && top_to_bottom);
    balance_three_stems::<false>(&mut fit.edges, dim);
    fit.fit_remaining(anchor);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::super::hints::{Dimension, EdgeFlags, PixelDelta};
    use super::super::Axis;
    fn stem_width(
        axis: &Axis,
        dim: Dimension,
        ppem: u16,
        width: i64,
        base_delta: i64,
        base: EdgeFlags,
        stem: EdgeFlags,
    ) -> i64 {
        let stems = super::Stems { axis, dim, ppem };
        let [width, base_delta] = [width, base_delta].map(PixelDelta::from_bits);
        stems.fitted(width, base_delta, base, stem).bits()
    }

    fn axis(standard: Option<i64>, extra_light: bool) -> Axis {
        let mut axis = Axis::EMPTY;
        if let Some(cur) = standard {
            axis.stems.widths.push(0);
            axis.standard_scaled = PixelDelta::from_bits(cur);
        }
        axis.extra_light = extra_light;
        axis
    }

    #[test]
    fn stems_are_quantized_lightly() {
        let h = Dimension::Horizontal;
        let plain = EdgeFlags::EMPTY;
        let standard = axis(Some(100), false);
        // Near the standard width: snapped to it.
        assert_eq!(stem_width(&standard, h, 20, 120, 0, plain, plain), 100);
        assert_eq!(stem_width(&standard, h, 20, -120, 0, plain, plain), -100);
        // Under three pixels: whole pixels plus small fractions.
        assert_eq!(stem_width(&standard, h, 20, 150, 0, plain, plain), 128 + 10);
        assert_eq!(stem_width(&standard, h, 20, 170, 0, plain, plain), 128 + 54);
        // Above: rounded, less part of the base edge's move at 20 ppem.
        assert_eq!(
            stem_width(&standard, h, 20, 300, 40, plain, plain),
            (300 - 20 + 32) & !63
        );
        // Without standard widths only the minimum applies.
        assert_eq!(
            stem_width(&axis(None, false), h, 20, 30, 0, EdgeFlags::ROUND, plain),
            64
        );
        assert_eq!(
            stem_width(&axis(None, false), h, 20, 30, 0, plain, plain),
            56
        );
        // Extra light axes and short vertical serifs keep their widths.
        assert_eq!(
            stem_width(&axis(Some(100), true), h, 20, 30, 0, plain, plain),
            30
        );
        let v = Dimension::Vertical;
        assert_eq!(
            stem_width(&standard, v, 20, 30, 0, plain, EdgeFlags::SERIF),
            30
        );
    }

    #[test]
    fn the_smallest_32_bit_width_stays_negative() {
        // Made positive in 32 bits the width stays negative, under the 7/8
        // pixel minimum, which then applies: -56, where 64 bits keep the width.
        let width = i64::from(i32::MIN);
        let h = Dimension::Horizontal;
        let plain = EdgeFlags::EMPTY;
        assert_eq!(
            stem_width(&axis(None, false), h, 20, width, 0, plain, plain),
            -56
        );
    }
}
