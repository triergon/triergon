//! Grid-fitting a glyph with the latin writing system, as FreeType's
//! default load runs it: stems are adjusted to whole pixels, without
//! snapping to standard widths and without the light, monochrome and LCD
//! modes' variations.
//!
//! Translated from FreeType 2.15.0 (see `docs/provenance.md`).

use super::super::hints::{
    Dimension, Edge, EdgeFlags, EdgeId, EdgeSlice, GlyphHints, Point, SegmentSlice,
};
use super::super::style::NONBASE;
use super::super::tables::{SCRIPTS, STYLES};
use super::adjust;
use super::{Axis, Metrics, analysis};
use crate::fixed::wrap32::{abs, mul_div, pix_round, wrap};
use crate::work::charge;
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
    /// Its entry in the style coverage, with its `NONBASE` bit.
    pub(in super::super) coverage: u16,
    /// Its flags in the adjustment database, through the reverse charmap;
    /// zero for none.
    pub(in super::super) adjustment: u16,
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
/// With [`Scope::Advance`] only the vertical edges are fitted, with each
/// point's coordinates set as the vertical analysis leaves them, which the
/// serif test of the horizontal fitting reads.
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
            for p in hints.points.as_mut_slice() {
                (p.u, p.v) = (i64::from(p.fy), i64::from(p.fx));
            }
            hint_edges(
                hints,
                Dimension::Horizontal,
                metrics,
                glyph.ppem,
                script.top_to_bottom,
                work,
            )?;
        }
        return Ok(());
    }
    let accent_height_limit =
        adjust::prepare(hints, metrics, glyph.adjustment, script.top_to_bottom, work)?;
    if glyph.coverage & NONBASE == 0 {
        analysis::compute_blue_edges(hints, metrics, work)?;
    }
    for dim in Dimension::BOTH {
        if dim == Dimension::Horizontal && !horizontal {
            continue;
        }
        hint_edges(hints, dim, metrics, glyph.ppem, script.top_to_bottom, work)?;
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
    width: i64,
    base_delta: i64,
    base_flags: EdgeFlags,
    stem_flags: EdgeFlags,
) -> i64 {
    if axis.extra_light {
        return width;
    }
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
        if let Some(standard) = axis.stems.widths().first() {
            if abs(dist - standard.cur) < 40 {
                dist = standard.cur.max(48);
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
    if width < 0 { wrap(-dist) } else { dist }
}

/// The edges of one dimension and what fitting them reads.
struct Fitter<'a> {
    edges: EdgeSlice<'a>,
    segments: SegmentSlice<'a>,
    points: &'a [Point],
    axis: &'a Axis,
    dim: Dimension,
    ppem: u16,
}

impl Fitter<'_> {
    /// Places edge `stem` at its fitted stem width from edge `base`.
    fn align_linked(&mut self, base: EdgeId, stem: EdgeId) {
        let (base_edge, stem_edge) = (self.edges[base], self.edges[stem]);
        let dist = wrap(stem_edge.opos - base_edge.opos);
        let base_delta = wrap(base_edge.pos - base_edge.opos);
        let fitted = stem_width(
            self.axis,
            self.dim,
            self.ppem,
            dist,
            base_delta,
            base_edge.flags,
            stem_edge.flags,
        );
        self.edges[stem].pos = wrap(base_edge.pos + fitted);
    }

    /// The fitted stem width between two edges, taking the first as unmoved.
    fn width(&self, from: EdgeId, to: EdgeId) -> i64 {
        let (a, b) = (self.edges[from], self.edges[to]);
        stem_width(
            self.axis,
            self.dim,
            self.ppem,
            wrap(b.opos - a.opos),
            0,
            a.flags,
            b.flags,
        )
    }

    /// The extent along the edge of `e`'s first and last segments: the `v`
    /// of their end points, as the points hold them now.
    fn extent(&self, e: EdgeId) -> (i64, i64) {
        let edge = self.edges[e];
        let ends = [self.segments[edge.first], self.segments[edge.last]];
        ends.iter()
            .flat_map(|s| [self.points[s.first].v, self.points[s.last].v])
            .fold((i64::MAX, i64::MIN), |(min, max), v| {
                (min.min(v), max.max(v))
            })
    }
    /// Places blue edges and fits their opposite edges at the stem width.
    #[inline]
    fn align_blues(&mut self, anchor: &mut Option<EdgeId>) {
        for e in (0..self.edges.len()).map(EdgeId) {
            if self.edges[e].flags.contains(EdgeFlags::DONE) {
                continue;
            }
            let mut link = self.edges[e].link;
            // A stem with a neutral and another blue zone keeps the other;
            // with two neutral ones, the first.
            if let Some(l) = link
                && self.edges[e].blue_edge.is_some()
                && self.edges[l].blue_edge.is_some()
            {
                if self.edges[l].flags.contains(EdgeFlags::NEUTRAL) {
                    self.edges[l].blue_edge = None;
                    self.edges[l].flags.remove(EdgeFlags::NEUTRAL);
                } else if self.edges[e].flags.contains(EdgeFlags::NEUTRAL) {
                    self.edges[e].blue_edge = None;
                    self.edges[e].flags.remove(EdgeFlags::NEUTRAL);
                }
            }
            let (blued, blue) = if let Some(blue) = self.edges[e].blue_edge {
                (e, blue)
            } else if let Some((l, blue)) =
                link.and_then(|l| self.edges[l].blue_edge.map(|b| (l, b)))
            {
                // The other edge of the stem is in a zone.
                link = Some(e);
                (l, blue)
            } else {
                continue;
            };
            self.edges[blued].pos = blue;
            self.edges[blued].flags.insert(EdgeFlags::DONE);
            if let Some(other) = link
                && self.edges[other].blue_edge.is_none()
            {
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
        let before = |pos: i64, limit: i64| {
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
            let org_len = wrap(other.opos - edge.opos);
            let cur_len = self.width(e, link);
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
                    let center = centred(wrap(edge.opos + (org_len >> 1)));
                    self.edges[e].pos = wrap(center - cur_len / 2);
                    self.edges[link].pos = wrap(self.edges[e].pos + cur_len);
                } else {
                    self.edges[e].pos = pix_round(edge.opos);
                }
                *anchor = Some(e);
                self.edges[e].flags.insert(EdgeFlags::DONE);
                self.align_linked(e, link);
                continue;
            };
            let anchor_edge = self.edges[a];
            let org_pos = wrap(anchor_edge.pos + (edge.opos - anchor_edge.opos));
            let org_center = wrap(org_pos + (org_len >> 1));
            if other.flags.contains(EdgeFlags::DONE) {
                self.edges[e].pos = wrap(other.pos - cur_len);
            } else if cur_len < 96 {
                let center = centred(org_center);
                self.edges[e].pos = wrap(center - cur_len / 2);
                self.edges[link].pos = wrap(center + cur_len / 2);
            } else {
                // Round the nearer end, keeping the width.
                let pos1 = pix_round(org_pos);
                let delta1 = abs(pos1 + (cur_len >> 1) - org_center);
                let pos2 = wrap(pix_round(org_pos + org_len) - cur_len);
                let delta2 = abs(pos2 + (cur_len >> 1) - org_center);
                self.edges[e].pos = if delta1 < delta2 { pos1 } else { pos2 };
                self.edges[link].pos = wrap(self.edges[e].pos + cur_len);
            }
            self.edges[e].flags.insert(EdgeFlags::DONE);
            self.edges[link].flags.insert(EdgeFlags::DONE);
            if let Some(previous) = e.before().next_back()
                && before(self.edges[e].pos, self.edges[previous].pos)
            {
                // Unless the stem would (almost, by 1/4 pixel) disappear.
                let previous = self.edges[previous].pos;
                if abs(self.edges[link].pos - previous) > 16 {
                    self.edges[e].pos = previous;
                }
            }
        }
        has_non_stem_edges
    }

    #[inline]
    fn balance_three_stems(&mut self) {
        let count = self.edges.len();
        // A lowercase m: six vertical edges sans serif, twelve with. Its three
        // stems keep their even spacing if they had it.
        if self.dim == Dimension::Horizontal && (count == 6 || count == 12) {
            let [e1, e2, e3] = (if count == 6 { [0, 2, 4] } else { [1, 5, 9] }).map(EdgeId);
            let dist1 = self.edges[e2].opos - self.edges[e1].opos;
            let dist2 = self.edges[e3].opos - self.edges[e2].opos;
            if abs(dist1 - dist2) < 8 {
                let delta = self.edges[e3].pos - (2 * self.edges[e2].pos - self.edges[e1].pos);
                let shift = |edge: &mut Edge| edge.pos = wrap(edge.pos - delta);
                shift(&mut self.edges[e3]);
                if let Some(link) = self.edges[e3].link {
                    shift(&mut self.edges[link]);
                }
                // The serifs move with the stem.
                if count == 12 {
                    shift(&mut self.edges[EdgeId(8)]);
                    shift(&mut self.edges[EdgeId(11)]);
                }
                self.edges[e3].flags.insert(EdgeFlags::DONE);
                if let Some(link) = self.edges[e3].link {
                    self.edges[link].flags.insert(EdgeFlags::DONE);
                }
            }
        }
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
                delta = wrap(self.edges[serif].opos - self.edges[e].opos);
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
                self.edges[e].pos = wrap(base.pos + (opos - base.opos));
            } else if let Some(a) = *anchor {
                let done = |i: &EdgeId| self.edges[*i].flags.contains(EdgeFlags::DONE);
                let previous = e.before().rev().find(done);
                let next = e.next().until(EdgeId(count)).find(done);
                self.edges[e].pos = wrap(if let (Some(b), Some(n)) = (previous, next) {
                    // Between the fitted edges around it.
                    let (b, n) = (self.edges[b], self.edges[n]);
                    if n.opos == b.opos {
                        b.pos
                    } else {
                        b.pos + mul_div(opos - b.opos, n.pos - b.pos, n.opos - b.opos)
                    }
                } else {
                    // From the anchor, in half pixels.
                    let anchor = self.edges[a];
                    anchor.pos + ((opos - anchor.opos + 16) & !31)
                });
            } else {
                self.edges[e].pos = pix_round(opos);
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
    work: &mut WorkBudget,
) -> Result<()> {
    let axis_hints = &mut hints.axis[dim.index()];
    let count = axis_hints.edges.len();
    charge(work, count * count + 1)?;
    let mut fit = Fitter {
        edges: axis_hints.edges.view_mut(),
        segments: axis_hints.segments.view(),
        points: hints.points.as_slice(),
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
    fit.balance_three_stems();
    if has_non_stem_edges || anchor.is_none() {
        fit.fit_remaining(&mut anchor);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::super::hints::{Dimension, EdgeFlags, Width};
    use super::super::Axis;
    use super::stem_width;

    fn axis(standard: Option<i64>, extra_light: bool) -> Axis {
        let mut axis = Axis::EMPTY;
        if let Some(cur) = standard {
            axis.stems.widths[0] = Width {
                org: 0,
                cur,
                fit: cur,
            };
            axis.stems.count = 1;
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
