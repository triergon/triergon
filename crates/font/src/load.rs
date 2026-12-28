//! Loading a glyph's outline and metrics at a scale, unhinted.

use crate::cff::{Cff, CharstringBounds};
use crate::fixed::{Scale, div_fix, mul_fix};
use crate::outline::{Outline, Point};
use crate::{Bounds, Font, GlyphId, Outlines, glyf};
use triergon_core::{Result, WorkBudget};

/// What loading a glyph reports besides its outline, at the scale it loads
/// at. A TrueType composite takes the metrics of its last `USE_MY_METRICS`
/// component; a CFF FontMatrix scales and offsets the advances.
///
/// Loaded unhinted ([`Font::outline_into`] in font units,
/// [`SizedFont::outline_into`] or [`SizedFont::load`] with
/// [`Load::Unhinted`] at a size), the advances are scaled and the box is the
/// outline's exact control box. With [`Load::Default`], the advances are
/// rounded to whole pixels and the box is fitted outwards to the pixel grid,
/// unless the size has zero pixels per em, which loads as unhinted.
///
/// [`SizedFont::outline_into`]: crate::SizedFont::outline_into
/// [`SizedFont::load`]: crate::SizedFont::load
/// [`Load::Unhinted`]: crate::Load::Unhinted
/// [`Load::Default`]: crate::Load::Default
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlyphMetrics {
    /// The horizontal advance.
    pub advance: i32,
    /// The vertical advance: the `vmtx` advance height where the face has
    /// vertical metrics ([`Font::has_vertical_metrics`]), else the
    /// typographic ascender minus descender. A TrueType glyph measures it
    /// between its scaled phantom points, from its header's `yMax` plus the
    /// top side bearing down by the advance height, and reads the distance
    /// back in font units as a 16-bit value before scaling it again.
    pub vertical_advance: i32,
    /// The vertical advance in font units, scaled to 16.16 pixels by the
    /// size's y scale for a glyph loaded at a size, by either load. The
    /// scaled result wraps to a signed 32-bit value.
    pub linear_vertical_advance: i32,
    /// From the origin to the left of the outline's control box (every
    /// point, off-curve ones too; zero for an outline without points).
    pub bearing_x: i32,
    /// From the origin up to the top of the control box.
    pub bearing_y: i32,
    /// The control box's width.
    pub width: i32,
    /// The control box's height, positive.
    pub height: i32,
}

impl GlyphMetrics {
    /// The metrics of `advances` and of the control box of `outline`.
    pub(crate) fn of(advances: Advances, outline: &Outline) -> Result<Self> {
        let [x_min, y_min, x_max, y_max] = control_box(outline);
        Ok(Self {
            advance: glyf::narrow(advances.horizontal)?,
            vertical_advance: glyf::narrow(advances.vertical)?,
            linear_vertical_advance: advances.vertical_units,
            bearing_x: x_min,
            bearing_y: y_max,
            width: x_max.wrapping_sub(x_min),
            height: y_max.wrapping_sub(y_min),
        })
    }
}

/// The box of every point of `outline`, control points included, as `[x_min,
/// y_min, x_max, y_max]`; zero for an outline without points.
pub(crate) fn control_box(outline: &Outline) -> [i32; 4] {
    let mut points = outline.points().iter().map(|p| p.point);
    let Some(first) = points.next() else {
        return [0; 4];
    };
    points.fold([first.x, first.y, first.x, first.y], |[a, b, c, d], p| {
        [a.min(p.x), b.min(p.y), c.max(p.x), d.max(p.y)]
    })
}

/// A glyph's advances at a scale, before any grid fitting: horizontal and
/// vertical, and the vertical one in font units.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Advances {
    pub(crate) horizontal: i64,
    pub(crate) vertical: i64,
    pub(crate) vertical_units: i32,
}

/// A glyph's control box before scaling, as its outline format records or draws
/// it: [`Font::control_box`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlBox {
    /// The glyph has no points: a `glyf` entry without data or contours, or a
    /// charstring that draws nothing.
    Empty,
    /// A TrueType glyph's `glyf` header box, as stored: minimum and maximum are
    /// not reordered, and a composite's box is its own header's.
    Glyf(Bounds),
    /// The box of every point a charstring draws, control points included, in
    /// unrounded 16.16 font units before the FontMatrix. A subpath's start counts
    /// once it draws.
    Charstring(CharstringBounds),
}

impl Font {
    /// Loads `glyph` into `outline`, replacing its contents, and returns its
    /// metrics. Points are in font units, unhinted, at the default instance of a
    /// variable font.
    ///
    /// A TrueType outline is shifted horizontally so that its left side bearing is
    /// the `hmtx` value, by `lsb - xMin` of the glyph whose metrics apply. CFF
    /// outlines are unshifted and built in whole font units (rounded down), then
    /// put through the FontMatrix in fixed point. [`Font::at_height`] loads
    /// outlines scaled to pixels.
    ///
    /// # Errors
    ///
    /// `Invalid` for a glyph outside the face or malformed glyph data, `Policy` for
    /// [`Limits`](crate::Limits) and the outline budget's errors. On error the outline holds
    /// whatever was loaded before the failure.
    pub fn outline_into(&self, glyph: GlyphId, outline: &mut Outline) -> Result<GlyphMetrics> {
        let mut work = WorkBudget::new(self.limits.work);
        self.load(glyph, Scale::UNITS, outline, &mut work)
    }

    /// Loads `glyph` without hinting, at the 16.16 `scale` (one for font
    /// units), and returns its metrics at that scale.
    pub(crate) fn load(
        &self,
        glyph: GlyphId,
        scale: Scale,
        outline: &mut Outline,
        work: &mut WorkBudget,
    ) -> Result<GlyphMetrics> {
        let index = self.check(glyph)?;
        let data = self.data.as_ref();
        let advances = match &self.outlines {
            Outlines::Glyf(table, _) => {
                outline.begin(self.limits.points);
                let m = table.outline(
                    &self.glyf_context(),
                    glyph,
                    scale,
                    outline,
                    work,
                    &mut glyf::Unhinted,
                )?;
                let (origin, advances) = self.glyf_advances(m, scale);
                if origin != 0 {
                    glyf::translate(outline.points_mut(), (-origin, 0))?;
                }
                advances
            }
            Outlines::Cff(cff) => {
                cff.load(data, glyph, scale, outline, &self.limits, work)?;
                self.cff_advances(cff, glyph, index, scale)?
            }
        };
        GlyphMetrics::of(advances, outline)
    }

    /// The advances of `glyph` in font units, as an unscaled load reports
    /// them, read without its points.
    pub(crate) fn unscaled_advances(
        &self,
        glyph: GlyphId,
        work: &mut WorkBudget,
    ) -> Result<Advances> {
        let index = self.check(glyph)?;
        match &self.outlines {
            Outlines::Glyf(table, _) => {
                let m = table.walk(&self.glyf_context(), index, work, &mut |_| Ok(()))?;
                Ok(self.glyf_advances(m, Scale::UNITS).1)
            }
            Outlines::Cff(cff) => self.cff_advances(cff, glyph, index, Scale::UNITS),
        }
    }

    /// The advances of a TrueType glyph whose metrics are `m`, between its
    /// phantom points scaled by `scale`, and the scaled origin the outline is
    /// moved by.
    pub(crate) fn glyf_advances(&self, m: glyf::Metrics, scale: Scale) -> (i64, Advances) {
        let data = self.data.as_ref();
        // The horizontal phantom points: the origin and the advance.
        let origin = i64::from(m.x_min) - i64::from(self.bearing(m.glyph));
        let advance = i64::from(self.hmtx.advance(data, m.glyph));
        let pp1 = mul_fix(origin, scale.x);
        let pp2 = mul_fix(origin + advance, scale.x);
        let vertical_units = match self.vmtx {
            Some(vmtx) => {
                // The vertical ones, scaled; their distance back in font
                // units, as a 16-bit advance height.
                let top = i64::from(m.y_max) + i64::from(vmtx.bearing(data, m.glyph));
                let bottom = top - i64::from(vmtx.advance(data, m.glyph));
                let (top, bottom) = (mul_fix(top, scale.y), mul_fix(bottom, scale.y));
                if top <= bottom {
                    0
                } else {
                    i32::from(div_fix(top - bottom, scale.y) as u16)
                }
            }
            None => self.made_up_vertical_advance(),
        };
        let advances = Advances {
            horizontal: pp2 - pp1,
            vertical: mul_fix(i64::from(vertical_units), scale.y),
            vertical_units,
        };
        (pp1, advances)
    }

    /// The four phantom points of a TrueType glyph whose metrics are `m`,
    /// in font units: its origin and advance on the baseline, then its top
    /// origin and the end of its vertical advance.
    pub(crate) fn phantom_points(&self, m: glyf::Metrics) -> [Point; 4] {
        let data = self.data.as_ref();
        let origin = i32::from(m.x_min) - self.bearing(m.glyph);
        let advance = i32::from(self.hmtx.advance(data, m.glyph));
        let (top, height) = if let Some(vmtx) = self.vmtx {
            (
                i32::from(m.y_max) + i32::from(vmtx.bearing(data, m.glyph)),
                i32::from(vmtx.advance(data, m.glyph)),
            )
        } else {
            let ascender = self.os2.map_or(self.hhea.ascender, |o| o.typo_ascender);
            (i32::from(ascender), self.made_up_vertical_advance())
        };
        [
            Point::new(origin, 0),
            Point::new(origin + advance, 0),
            Point::new(origin, top),
            Point::new(origin, top - height),
        ]
    }

    /// The advances of a CFF glyph at `scale`, through the FontMatrix.
    pub(crate) fn cff_advances(
        &self,
        cff: &Cff,
        glyph: GlyphId,
        index: u16,
        scale: Scale,
    ) -> Result<Advances> {
        let data = self.data.as_ref();
        let vertical_units = match self.vmtx {
            Some(vmtx) => i32::from(vmtx.advance(data, index)),
            None => self.made_up_vertical_advance(),
        };
        let (horizontal, vertical) = cff.advances(
            data,
            glyph,
            self.hmtx.advance(data, index),
            vertical_units,
            scale,
        )?;
        Ok(Advances {
            horizontal,
            vertical,
            vertical_units,
        })
    }

    /// The charstring operators `glyph`'s program executes, with its subroutines
    /// and `seac` components; empty for TrueType outlines. It shows which
    /// operators the glyphs of a corpus exercise.
    ///
    /// # Errors
    ///
    /// Those of [`Self::outline_into`], which it runs into `scratch`.
    #[cfg(feature = "reference-trace")]
    pub fn charstring_operators(
        &self,
        glyph: GlyphId,
        scratch: &mut Outline,
    ) -> Result<crate::reference_trace::OperatorSet> {
        self.check(glyph)?;
        match &self.outlines {
            Outlines::Glyf(..) => Ok(crate::reference_trace::OperatorSet::default()),
            Outlines::Cff(cff) => {
                let mut work = WorkBudget::new(self.limits.work);
                cff.operators(self.data.as_ref(), glyph, scratch, &self.limits, &mut work)
            }
        }
    }

    /// The control box of `glyph`, read without building its outline: the
    /// `glyf` header box of a TrueType glyph, the box of every point a CFF or CFF2
    /// charstring draws.
    ///
    /// # Errors
    ///
    /// `Invalid` for a glyph outside the face and malformed glyph data (a `glyf`
    /// header cut short, a charstring that fails); `Policy` when a charstring
    /// exceeds `work` or the [`Limits`](crate::Limits) depth. No point limit applies.
    pub fn control_box(&self, glyph: GlyphId, work: &mut WorkBudget) -> Result<ControlBox> {
        self.check(glyph)?;
        let data = self.data.as_ref();
        match &self.outlines {
            Outlines::Glyf(table, _) => Ok(table
                .header(data, glyph.0)?
                .map_or(ControlBox::Empty, |header| ControlBox::Glyf(header.bounds))),
            Outlines::Cff(cff) => {
                let bounds = cff.bounds(data, glyph, &self.limits, work)?;
                Ok(bounds.map_or(ControlBox::Empty, ControlBox::Charstring))
            }
        }
    }

    pub(crate) fn glyf_context(&self) -> glyf::Context<'_> {
        glyf::Context {
            data: self.data.as_ref(),
            glyph_count: self.glyph_count,
            limits: &self.limits,
        }
    }

    /// The `hmtx` left side bearing of a glyph known to be in the face.
    fn bearing(&self, glyph: u16) -> i32 {
        i32::from(self.hmtx.bearing(self.data.as_ref(), glyph))
    }

    /// The vertical advance of a face without vertical metrics: the
    /// typographic ascender minus descender of `OS/2`, else those of `hhea`,
    /// in font units.
    fn made_up_vertical_advance(&self) -> i32 {
        match self.os2 {
            Some(os2) => i32::from(os2.typo_ascender) - i32::from(os2.typo_descender),
            None => i32::from(self.hhea.ascender) - i32::from(self.hhea.descender),
        }
    }
}
