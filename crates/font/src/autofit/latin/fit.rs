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

/// How much of a glyph to hint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) enum Scope {
    /// Both dimensions and every point: the hinted outline.
    Outline,
    /// The horizontal edges only, which are all the advance depends on.
    Advance,
}

/// What hinting needs to know of the glyph besides its outline.
#[derive(Clone, Copy, Debug)]
pub(in super::super) struct Glyph {
    /// Its entry in the style coverage.
    pub(in super::super) coverage: CoverageEntry,
    /// Its flags in the adjustment database, through the reverse charmap;
    /// zero for none.
    pub(in super::super) adjustment: super::Adjustment,
    /// The size's pixels per em.
    pub(in super::super) ppem: u16,
    /// Whether the face is italic, which turns horizontal hinting off.
    pub(in super::super) italic: bool,
}

/// Hints the glyph loaded into `hints` (scaled by the metrics' scales,
/// `x_scale` and the x height adjusted `y_scale`) with `metrics`, scaled.
///
/// Horizontally, unless the face is italic: vertical edges are found and
/// fitted. Vertically: accents are first prepared as the adjustment
/// database asks (tildes stretched and aligned, blue zones kept off
/// diacritics), horizontal edges are found and given their blue zones
/// (base characters only), then fitted. In each dimension the points then
/// follow the edges, strong points are interpolated between them and weak
/// points between those; vertically, diacritics are last kept a pixel away
/// from their base.
///
/// [`Scope::Advance`] only fits vertical edges and checks serifs in font units.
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

/// The width of a stem for the default load, with stem adjustment and
/// without snapping: that of a stem from an edge with flags `base_flags`
/// moved by `base_delta`, lightly quantized. Widths of extra light axes and
/// of vertical serifs under three pixels stay; others grow to 1 pixel
/// (round edges under 1.25 pixel) or 7/8, snap to the standard width within
/// 5/8 pixel, keep small fractions under three pixels, and round above,
/// less part of the base edge's move at under 30 pixels per em. A width of
/// `i32::MIN` stays negative when made positive.
fn stem_width(
    axis: &Axis,
    dim: Dimension,
    ppem: u16,
    width: PixelDelta,
    base_delta: PixelDelta,
    base_flags: EdgeFlags,
    stem_flags: EdgeFlags,
) -> PixelDelta {
    if axis.extra_light {
        return width;
    }
    let (width, base_delta) = (width.bits(), base_delta.bits());
    let vertical = dim == Dimension::Vertical;
    let mut dist = abs(width);
    if !(stem_flags.contains(EdgeFlags::SERIF) && vertical && dist < 3 * 64) {
        if base_flags.contains(EdgeFlags::ROUND) {
            if dist < 80 {
                dist = 64;
            }
        } else if dist < 56 {
            dist = 56;
        }
        if !axis.stems.widths.is_empty() {
            if abs(dist - axis.standard_scaled.bits()) < 40 {
                dist = axis.standard_scaled.bits().max(48);
            } else if dist < 3 * 64 {
                let fraction = dist & 63;
                let kept = if fraction < 10 {
                    fraction
                } else if fraction < 32 {
                    10
                } else if fraction < 54 {
                    54
                } else {
                    fraction
                };
                dist = wrap((dist & !63) + kept);
            } else {
                // Rounding both the stem's start and its length can move its
                // end far at small sizes: take back part of the start's move
                // when both go the same way.
                let mut bdelta = 0;
                if (width > 0 && base_delta > 0) || (width < 0 && base_delta < 0) {
                    let ppem = i64::from(ppem);
                    if ppem < 10 {
                        bdelta = base_delta;
                    } else if ppem < 30 {
                        bdelta = wrap(base_delta * (30 - ppem)) / 20;
                    }
                    bdelta = abs(bdelta);
                }
                dist = wrap((dist - bdelta + 32) & !63);
            }
        }
    }
    PixelDelta::from_bits(if width < 0 { -dist } else { dist })
}

#[derive(Clone, Copy)]
enum SerifExtent {
    FontUnits,
    Scaled,
}

/// The edges of one dimension and what fitting them reads.
struct Fitter<'a> {
    edges: EdgeSlice<'a>,
    segments: SegmentSlice<'a>,
    points: &'a [Point],
    serif_extent: SerifExtent,
    axis: &'a Axis,
    dim: Dimension,
    ppem: u16,
}

impl Fitter<'_> {
    /// Places edge `stem` at its fitted stem width from edge `base`.
    fn align_linked(&mut self, base: EdgeId, stem: EdgeId) {
        let (base_edge, stem_edge) = (self.edges[base], self.edges[stem]);
        let dist = stem_edge.opos.distance_from(base_edge.opos);
        let base_delta = base_edge.pos.distance_from(base_edge.opos);
        let fitted = stem_width(
            self.axis,
            self.dim,
            self.ppem,
            dist,
            base_delta,
            base_edge.flags,
            stem_edge.flags,
        );
        self.edges[stem].pos = base_edge.pos.shifted(fitted);
    }

    /// The fitted stem width between two edges, taking the first as unmoved.
    fn width(&self, from: EdgeId, to: EdgeId) -> PixelDelta {
        let (a, b) = (self.edges[from], self.edges[to]);
        stem_width(
            self.axis,
            self.dim,
            self.ppem,
            b.opos.distance_from(a.opos),
            PixelDelta::ZERO,
            a.flags,
            b.flags,
        )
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
            let Some((blued, opposite)) = place_blue::<true>(&mut self.edges, e) else {
                continue;
            };
            if let Some(other) = opposite {
                self.align_linked(blued, other);
                self.edges[other].flags.insert(EdgeFlags::DONE);
            }
            if anchor.is_none() {
                *anchor = Some(e);
            }
        }
    }

    /// Fits stems in edge order around the first fitted edge.
    #[inline]
    fn fit_stems(&mut self, anchor: &mut Option<EdgeId>, top_to_bottom: bool) -> bool {
        let count = self.edges.len();
        // Whether `pos` lies before the position `limit` in the edges' order.
        let before = |pos: PixelPosition, limit: PixelPosition| {
            if top_to_bottom {
                pos > limit
            } else {
                pos < limit
            }
        };
        let mut has_non_stem_edges = false;
        for e in (0..count).map(EdgeId) {
            if self.edges[e].flags.contains(EdgeFlags::DONE) {
                continue;
            }
            let Some(link) = self.edges[e].link else {
                has_non_stem_edges = true;
                continue;
            };
            if self.edges[link].blue_edge.is_some() {
                // FreeType does not expect this.
                self.align_linked(link, e);
                self.edges[e].flags.insert(EdgeFlags::DONE);
                continue;
            }
            let (edge, other) = (self.edges[e], self.edges[link]);
            let org_len = other.opos.distance_from(edge.opos).bits();
            let cur_len = self.width(e, link).bits();
            // Stems up to a pixel wide centre between pixels; up to 1.5 pixels,
            // off centre.
            let (u_off, d_off) = if cur_len <= 64 { (32, 32) } else { (38, 26) };
            let centred = |org_center: i64| {
                let pos = pix_round(org_center);
                let error1 = abs(org_center - (pos - u_off));
                let error2 = abs(org_center - (pos + d_off));
                wrap(if error1 < error2 {
                    pos - u_off
                } else {
                    pos + d_off
                })
            };
            let Some(a) = *anchor else {
                // The first stem.
                if cur_len < 96 {
                    let center = centred(wrap(edge.opos.bits() + (org_len >> 1)));
                    self.edges[e].pos = PixelPosition::from_bits(center - cur_len / 2);
                    self.edges[link].pos =
                        self.edges[e].pos.shifted(PixelDelta::from_bits(cur_len));
                } else {
                    self.edges[e].pos = edge.opos.rounded();
                }
                *anchor = Some(e);
                self.edges[e].flags.insert(EdgeFlags::DONE);
                self.align_linked(e, link);
                continue;
            };
            let anchor_edge = self.edges[a];
            let org_pos = anchor_edge
                .pos
                .shifted(edge.opos.distance_from(anchor_edge.opos))
                .bits();
            let org_center = wrap(org_pos + (org_len >> 1));
            if other.flags.contains(EdgeFlags::DONE) {
                self.edges[e].pos = other.pos.shifted(PixelDelta::from_bits(-cur_len));
            } else if cur_len < 96 {
                let center = centred(org_center);
                self.edges[e].pos = PixelPosition::from_bits(center - cur_len / 2);
                self.edges[link].pos = PixelPosition::from_bits(center + cur_len / 2);
            } else {
                // Round the nearer end, keeping the width.
                let pos1 = pix_round(org_pos);
                let delta1 = abs(pos1 + (cur_len >> 1) - org_center);
                let pos2 = wrap(pix_round(org_pos + org_len) - cur_len);
                let delta2 = abs(pos2 + (cur_len >> 1) - org_center);
                self.edges[e].pos =
                    PixelPosition::from_bits(if delta1 < delta2 { pos1 } else { pos2 });
                self.edges[link].pos = self.edges[e].pos.shifted(PixelDelta::from_bits(cur_len));
            }
            self.edges[e].flags.insert(EdgeFlags::DONE);
            self.edges[link].flags.insert(EdgeFlags::DONE);
            if let Some(previous) = e.before().next_back()
                && before(self.edges[e].pos, self.edges[previous].pos)
            {
                // Unless the stem would (almost, by 1/4 pixel) disappear.
                let previous = self.edges[previous].pos;
                if abs(self.edges[link].pos.distance_from(previous).bits()) > 16 {
                    self.edges[e].pos = previous;
                }
            }
        }
        has_non_stem_edges
    }

    /// Follows the stem for a nearby serif and places standalone edges.
    #[inline]
    fn fit_remaining(&mut self, anchor: &mut Option<EdgeId>) {
        let count = self.edges.len();
        // Serifs and single edges. None of them has a link, so FreeType's
        // checks against crossing a neighbour never apply here.
        for e in (0..count).map(EdgeId) {
            if self.edges[e].flags.contains(EdgeFlags::DONE) {
                continue;
            }
            let mut delta = 1000;
            if let Some(serif) = self.edges[e].serif {
                delta = self.edges[serif]
                    .opos
                    .distance_from(self.edges[e].opos)
                    .bits();
                let (top, bottom) = if delta < 0 {
                    delta = wrap(-delta);
                    (e, serif)
                } else {
                    (serif, e)
                };
                if delta < 64 + 32 {
                    // Not a real serif if an edge between the two overlaps
                    // them, such as an accent near its base.
                    let (top_min, top_max) = self.extent(top);
                    let (bottom_min, bottom_max) = self.extent(bottom);
                    let (min_pos, max_pos) = (top_min.min(bottom_min), top_max.max(bottom_max));
                    let overlapped = bottom.next().until(top).any(|between| {
                        let (e_min, e_max) = self.extent(between);
                        !((e_min < min_pos && e_max < min_pos)
                            || (e_min > max_pos && e_max > max_pos))
                    });
                    if overlapped {
                        continue;
                    }
                }
            }
            let opos = self.edges[e].opos;
            if delta < 64 + 16 {
                // A serif within 1.25 pixels of its base follows it.
                let base = self.edges[self.edges[e].serif.unwrap_or(e)];
                self.edges[e].pos = base.pos.shifted(opos.distance_from(base.opos));
            } else if let Some(a) = *anchor {
                let done = |i: &EdgeId| self.edges[*i].flags.contains(EdgeFlags::DONE);
                let previous = e.before().rev().find(done);
                let next = e.next().until(EdgeId(count)).find(done);
                self.edges[e].pos =
                    PixelPosition::from_bits(if let (Some(b), Some(n)) = (previous, next) {
                        // Between the fitted edges around it.
                        let (b, n) = (self.edges[b], self.edges[n]);
                        if n.opos == b.opos {
                            b.pos.bits()
                        } else {
                            b.pos.bits()
                                + mul_div(
                                    opos.distance_from(b.opos).bits(),
                                    n.pos.distance_from(b.pos).bits(),
                                    n.opos.distance_from(b.opos).bits(),
                                )
                        }
                    } else {
                        // From the anchor, in half pixels.
                        let anchor = self.edges[a];
                        anchor.pos.bits() + ((opos.bits() - anchor.opos.bits() + 16) & !31)
                    });
            } else {
                self.edges[e].pos = opos.rounded();
                *anchor = Some(e);
            }
            self.edges[e].flags.insert(EdgeFlags::DONE);
        }
    }
}

/// Fits the edges of `dim` to the pixel grid.
///
/// Horizontal edges in blue zones go to the zones' fitted positions first,
/// with the other edge of their stem at the stem's width. Then every stem
/// is fitted in order: the first one centred on the pixel grid (stems under
/// 1.5 pixels between half pixels), later ones keeping their distance to it
/// rounded, and none crossing the stem before it unless that would almost
/// close it. A lowercase m's three vertical stems are kept evenly spaced.
/// Last, serifs follow their stem, and remaining edges are interpolated
/// between fitted ones or rounded from the first.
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
        axis: &metrics.axis[dim.index()],
        dim,
        ppem,
    };
    let mut anchor = None;
    if dim == Dimension::Vertical {
        fit.align_blues(&mut anchor);
    }
    let has_non_stem_edges =
        fit.fit_stems(&mut anchor, dim == Dimension::Vertical && top_to_bottom);
    balance_three_stems::<false>(&mut fit.edges, dim);
    if has_non_stem_edges || anchor.is_none() {
        fit.fit_remaining(&mut anchor);
    }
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
        super::stem_width(
            axis,
            dim,
            ppem,
            PixelDelta::from_bits(width),
            PixelDelta::from_bits(base_delta),
            base,
            stem,
        )
        .bits()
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
