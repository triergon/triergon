//! One glyph's bitmaps: the 3D transform of `\frx` `\fry` `\frz` `\fax` `\fay`,
//! its quantisation against the glyph's run, the border or opaque box, and their
//! rasterisation, as libass draws them.
//! Translated from libass 0.17.5 (see `docs/provenance.md`).

use std::ops::Deref;
use std::sync::Arc;

use triergon_core::{Error, Result, WorkBudget};

use super::compose::{Border, Effects};
use crate::bitmap::Bitmap;
use crate::fp;
use crate::geometry::{OUTLINE_MAX, Rect, Vector, round_ties_even_i32};
use crate::raster::Raster;
use crate::shape::Shape;
use crate::stroke::{Pen, stroke as stroke_outline};
use crate::transform::{
    BitmapTransform, MAX_PERSP_SCALE, Matrix, POSITION_PRECISION, Quantized, RunOffset,
};

/// Stroker tolerance in outline units; outlines are scaled so it suffices.
const STROKER_PRECISION: i32 = 16;

/// Where and how one glyph is placed: the per-glyph inputs of libass's
/// transform.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    /// `\frx`, `\fry`, `\frz` in degrees.
    pub rotation: [f64; 3],
    /// `\fax`, `\fay`.
    pub shear: [f64; 2],
    /// The glyph's horizontal and vertical scale.
    pub scale: [f64; 2],
    /// Offset of the glyph from the rotation origin, 26.6.
    pub shift: Vector,
    /// The ascender, 26.6: the distance from the baseline up to the top of the
    /// opaque box, which the `\fax` shear is also measured from.
    pub ascender: i32,
    /// The descender, 26.6, positive below the baseline: the distance down to
    /// the bottom of the opaque box.
    pub descender: i32,
    /// The width of the opaque box before its border, 26.6: the glyph's
    /// advance plus the scaled `\fsp` letter spacing.
    pub advance: i32,
    /// The font scale correction: `scale` times it is
    /// the scale the style asks for, which the opaque box is scaled by again,
    /// as VSFilter does. 1 for a drawing.
    pub scale_fix: f64,
    /// Position of the glyph origin in the frame, 26.6.
    pub position: Vector,
    /// Scale (x and y) from outline units to 26.6 before the transform: the
    /// font scale, or the drawing scale.
    pub outline_scale: [f64; 2],
    /// Offset (x and y), 26.6, added after `outline_scale`: zero for a glyph,
    /// the baseline offset of a drawing.
    pub outline_offset: [f64; 2],
}

/// Frame-wide scales of the renderer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameScale {
    /// Scales of `\blur` (x and y); y also sets the perspective distance.
    pub blur: [f64; 2],
    /// Scales of border widths and shadow offsets (x and y).
    pub border: [f64; 2],
    /// The pixel aspect correction applied to x.
    pub pixel_aspect: f64,
}

/// What [`Run::render`] draws: a glyph or drawing shape, where and how, with
/// the transform that places it.
#[derive(Clone, Copy, Debug)]
pub struct GlyphRequest<'a> {
    shape: &'a Shape,
    placement: &'a Placement,
    frame: &'a FrameScale,
    effects: &'a Effects,
    transform: GlyphTransform,
}

impl<'a> GlyphRequest<'a> {
    /// The glyph or drawing `shape`, in outline units, y down, whose first
    /// outline is the one stroked for a border; placed by `placement` in a
    /// frame scaled by `frame`, with the `effects` of its run, whose border
    /// is drawn alongside the glyph: the stroked outline, or the opaque box
    /// when it is shown or the run casts a shadow.
    pub fn new(
        shape: &'a Shape,
        placement: &'a Placement,
        frame: &'a FrameScale,
        effects: &'a Effects,
    ) -> Self {
        Self {
            shape,
            placement,
            frame,
            effects,
            transform: GlyphTransform::new(placement, frame),
        }
    }

    /// The glyph or drawing.
    pub fn shape(&self) -> &'a Shape {
        self.shape
    }

    /// The glyph's transform from outline units to frame 26.6, before it is
    /// quantised. A renderer times `\kf` karaoke by the least x of the first
    /// outline under it ([`Outline::min_transformed_x`]).
    ///
    /// [`Outline::min_transformed_x`]: crate::Outline::min_transformed_x
    pub fn matrix(&self) -> &Matrix {
        self.transform.matrix()
    }
}

/// The matrices of a glyph's transform.
#[derive(Clone, Copy, Debug, PartialEq)]
struct GlyphTransform {
    /// From 26.6 glyph space to the frame: shear, the three rotations about the
    /// origin `shift` away, perspective at distance 20000 · the y blur scale,
    /// then the move to the position.
    glyph: Matrix,
    /// `glyph` after the outline scale and offset.
    outline: Matrix,
}

impl GlyphTransform {
    fn new(p: &Placement, frame: &FrameScale) -> Self {
        let to_radians = std::f64::consts::PI / 180.0;
        let [frx, fry, frz] = p.rotation.map(|degrees| to_radians * degrees);
        let (sx, cx) = (-frx.sin(), frx.cos());
        let (sy, cy) = (fry.sin(), fry.cos());
        let (sz, cz) = (-frz.sin(), frz.cos());

        let fax = p.shear[0] * p.scale[0] / p.scale[1];
        let fay = p.shear[1] * p.scale[1] / p.scale[0];
        let x1 = [1.0, fax, f64::from(p.shift.x) + f64::from(p.ascender) * fax];
        let y1 = [fay, 1.0, f64::from(p.shift.y)];

        let mut x2 = [0.0; 3];
        let mut y2 = [0.0; 3];
        for i in 0..3 {
            x2[i] = x1[i] * cz - y1[i] * sz;
            y2[i] = x1[i] * sz + y1[i] * cz;
        }
        let y3 = y2.map(|v| v * cx);
        let z3 = y2.map(|v| v * sx);
        let mut x4 = [0.0; 3];
        let mut z4 = [0.0; 3];
        for i in 0..3 {
            x4[i] = x2[i] * cy - z3[i] * sy;
            z4[i] = x2[i] * sy + z3[i] * cy;
        }
        let dist = 20000.0 * frame.blur[1];
        z4[2] += dist;

        let scale_x = dist * frame.pixel_aspect;
        let offs_x = f64::from(p.position.x) - f64::from(p.shift.x) * frame.pixel_aspect;
        let offs_y = f64::from(p.position.y.wrapping_sub(p.shift.y));
        let mut m = [[0.0; 3]; 3];
        for i in 0..3 {
            m[0][i] = z4[i] * offs_x + x4[i] * scale_x;
            m[1][i] = z4[i] * offs_y + y3[i] * dist;
            m[2][i] = z4[i];
        }
        let glyph = Matrix(m);
        Self {
            glyph,
            outline: glyph.prescaled(p.outline_scale, p.outline_offset),
        }
    }

    /// The matrix from outline units to frame 26.6.
    fn matrix(&self) -> &Matrix {
        &self.outline
    }

    /// The opaque box's matrix: the unit square scaled to the advance and
    /// height plus the border, which VSFilter scales by the font scale a second
    /// time.
    fn opaque_box(&self, p: &Placement, frame: &FrameScale, size: [f64; 2]) -> Matrix {
        let mut bord = [
            64.0 * size[0] * frame.border[0] / frame.pixel_aspect,
            64.0 * size[1] * frame.border[1],
        ];
        let mut width = f64::from(p.advance);
        let mut height = f64::from(p.ascender.wrapping_add(p.descender));
        let orig = [p.scale[0] * p.scale_fix, p.scale[1] * p.scale_fix];
        bord[0] *= orig[0];
        bord[1] *= orig[1];
        width *= orig[0];
        height *= orig[1];
        // At least a pixel, to avoid gaps.
        let bord = bord.map(|b| fp::max(64.0, b));
        let scale = [
            (width + 2.0 * bord[0]) / 64.0,
            (height + 2.0 * bord[1]) / 64.0,
        ];
        let offset = [-bord[0], -bord[1] - f64::from(p.ascender)];
        self.glyph.prescaled(scale, offset)
    }
}

impl Matrix {
    /// The matrix with a per-axis scale and offset applied to its input first.
    fn prescaled(&self, scale: [f64; 2], offset: [f64; 2]) -> Self {
        Self(self.0.map(|r| {
            [
                r[0] * scale[0],
                r[1] * scale[1],
                r[0] * offset[0] + r[1] * offset[1] + r[2],
            ]
        }))
    }
}

/// How a glyph's border is stroked: the scale its outline is stroked at and
/// the border widths at that scale. The border of a shape under equal strokes
/// is the same outline, so a renderer keys the stroked outline by the shape
/// and this, as libass's outline cache keys a border.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BorderStroke {
    /// The outline is scaled by 2^order (x and y) before stroking.
    scale_order: [i32; 2],
    /// Border widths in 1/16 outline units at that scale.
    size: Vector,
}

impl BorderStroke {
    /// The stroke of a border `size` pixels wide and the matrix of the
    /// stroked outline, from the glyph's centred matrix `m` and its outline
    /// matrix: the outline is scaled by powers of two so the stroker's fixed
    /// tolerance stays near 1/8 pixel after the transform. `None` when the
    /// border is out of range.
    fn new(
        m: &Matrix,
        outline: &Matrix,
        cbox: &Rect,
        p: &Placement,
        frame: &FrameScale,
        size: [f64; 2],
    ) -> Option<(Self, Matrix)> {
        let bord_x = 64.0 * frame.border[0] * size[0] / p.outline_scale[0] / frame.pixel_aspect;
        let bord_y = 64.0 * frame.border[1] * size[1] / p.outline_scale[1];
        // Half extents after stroking.
        let dx = f64::from(cbox.x_max - cbox.x_min) / 2.0 + (bord_x + 64.0);
        let dy = f64::from(cbox.y_max - cbox.y_min) / 2.0 + (bord_y + 64.0);
        let m = &m.0;
        let (mxx, mxy) = (m[0][0].abs(), m[0][1].abs());
        let (myx, myy) = (m[1][0].abs(), m[1][1].abs());
        let (mzx, mzy) = (m[2][0].abs(), m[2][1].abs());
        let z0 = m[2][2] - mzx * dx - mzy * dy;
        let mut w = 1.0 / fp::max(z0, m[2][2] / MAX_PERSP_SCALE);
        let x_lim = mxx * dx + mxy * dy;
        let y_lim = myx * dx + myy * dy;
        let rz = fp::max(x_lim, y_lim) * w;
        w *= f64::from(STROKER_PRECISION) / POSITION_PRECISION;
        let (_, order_x) = fp::frexp(w * (fp::max(mxx, myx) + mzx * rz));
        let (_, order_y) = fp::frexp(w * (fp::max(mxy, myy) + mzy * rz));
        let bord_x = fp::ldexp(bord_x, order_x);
        let bord_y = fp::ldexp(bord_y, order_y);
        let limit = f64::from(OUTLINE_MAX);
        if !(bord_x < limit && bord_y < limit) {
            return None;
        }
        let stroke = Self {
            scale_order: [order_x, order_y],
            size: Vector::new(
                round_ties_even_i32(bord_x / f64::from(STROKER_PRECISION)),
                round_ties_even_i32(bord_y / f64::from(STROKER_PRECISION)),
            ),
        };
        let matrix = Matrix(
            outline
                .0
                .map(|r| [fp::ldexp(r[0], -order_x), fp::ldexp(r[1], -order_y), r[2]]),
        );
        Some((stroke, matrix))
    }

    /// Whether the border rounds to nothing, so the fill stands in for it.
    fn is_empty(&self) -> bool {
        self.size == Vector::default()
    }

    /// The border of `glyph`: its first outline scaled and stroked, as
    /// libass builds a border outline, in storage of exactly its size (the
    /// stroker grows it in the raster's scratch). `None` when it cannot be
    /// stroked within the coordinate range; the glyph then has no border.
    ///
    /// # Errors
    ///
    /// `Policy` when `work` or the limits run out, and the budget's errors.
    pub fn stroke(
        &self,
        raster: &mut Raster,
        glyph: &Shape,
        work: &mut WorkBudget,
    ) -> Result<Option<Shape>> {
        let source = &glyph.outlines()[0];
        if self.is_empty() || source.is_empty() {
            return Ok(Some(Shape::new(&raster.budget)));
        }
        let pen = Pen {
            width: Vector::new(
                self.size.x.wrapping_mul(STROKER_PRECISION),
                self.size.y.wrapping_mul(STROKER_PRECISION),
            ),
            tolerance: STROKER_PRECISION,
        };
        let scaled = &mut raster.transformed;
        let border = &mut raster.stroked;
        let points = raster.limits.outline_points;
        let stroked = scaled
            .rebuild(|[first, _]| source.scale_pow2_into(first, self.scale_order))
            .and_then(|()| stroke_outline(&scaled.outlines()[0], &pen, points, border, work));
        match stroked {
            Ok(()) => border.try_clone().map(Some),
            Err(Error::Invalid(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// The sub-pixel origin of a composited run, set by its first drawn glyph.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Run {
    origin: Origin,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Origin {
    /// Of the last glyph placed: no glyph is drawn yet.
    Provisional(RunOffset),
    /// Of the first drawn glyph.
    Fixed(RunOffset),
}

impl Origin {
    fn offset(self) -> RunOffset {
        match self {
            Self::Provisional(offset) | Self::Fixed(offset) => offset,
        }
    }
}

impl Default for Origin {
    fn default() -> Self {
        Self::Provisional(RunOffset::default())
    }
}

/// Where a glyph's border bitmap comes from once the glyph is placed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum PlacedBorder {
    /// No border: none is drawn, or it leaves the coordinate range.
    None,
    /// The border rounds to nothing, and the fill's bitmap stands in for it.
    Fill,
    /// The opaque box, which does not depend on the glyph's shape: the
    /// [`Shape::unit_box`] under this transform, `None` when the transform
    /// leaves the coordinate range and no box is drawn.
    Box(Option<Quantized>),
    /// The glyph's first outline stroked, then placed.
    Stroke(PlacedStroke),
}

/// A glyph's stroked border, placed in its run before it is stroked: how its
/// outline is stroked, and the transform the stroked outline is placed by.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlacedStroke {
    stroke: BorderStroke,
    /// The stroked outline's matrix.
    matrix: Matrix,
    /// The run's sub-pixel origin, which the border is placed against.
    offset: RunOffset,
}

impl PlacedStroke {
    /// How the glyph's outline is stroked.
    pub fn stroke(&self) -> BorderStroke {
        self.stroke
    }

    /// The stroked border placed in the run, `stroked` being the glyph's
    /// outline as [`BorderStroke::stroke`] strokes it. `None` when its
    /// transform leaves the coordinate range; the glyph then has no border,
    /// as in libass.
    pub fn place(&self, stroked: &Shape) -> Option<Quantized> {
        let quantized = BitmapTransform::quantize(&self.matrix, stroked.cbox(), Some(self.offset))?;
        Some(quantized.placed)
    }
}

/// A glyph quantised and placed in its run, before any of it is drawn: what
/// its fill and border bitmaps are drawn from and under which transforms.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GlyphPlacement {
    fill: Quantized,
    border: PlacedBorder,
}

impl Run {
    /// Places one glyph of the run without drawing it: its transform is
    /// quantised against the run's sub-pixel origin (a glyph that comes
    /// before any drawn one sets that origin), and its border is placed
    /// against the same origin. `None` when the glyph's transform is
    /// degenerate or out of range: nothing of it is drawn, as in libass.
    ///
    /// Draw its bitmaps, then [`add`](Run::add) them before placing the next
    /// glyph, which sets the run's origin again if this one draws nothing.
    pub(crate) fn place(&mut self, request: &GlyphRequest<'_>) -> Option<GlyphPlacement> {
        let GlyphRequest {
            shape,
            placement,
            frame,
            effects,
            transform,
        } = request;
        let continued = match self.origin {
            Origin::Provisional(_) => None,
            Origin::Fixed(offset) => Some(offset),
        };
        let quantized = BitmapTransform::quantize(transform.matrix(), shape.cbox(), continued)?;
        let offset = continued.unwrap_or_else(|| {
            self.origin = Origin::Provisional(quantized.remainder);
            quantized.remainder
        });
        let mut out = GlyphPlacement {
            fill: quantized.placed,
            border: PlacedBorder::None,
        };
        match effects.border {
            Border::None => {}
            Border::OpaqueBox { size, shown } => {
                if shown || effects.casts_shadow() {
                    let m = transform.opaque_box(placement, frame, size);
                    let q = BitmapTransform::quantize(&m, &UNIT_BOX, Some(offset));
                    out.border = PlacedBorder::Box(q.map(|q| q.placed));
                }
            }
            Border::Outline { size, .. } => {
                let stroke = BorderStroke::new(
                    &quantized.centred,
                    transform.matrix(),
                    shape.cbox(),
                    placement,
                    frame,
                    size,
                );
                if let Some((stroke, matrix)) = stroke {
                    out.border = if stroke.is_empty() {
                        PlacedBorder::Fill
                    } else {
                        PlacedBorder::Stroke(PlacedStroke {
                            stroke,
                            matrix,
                            offset,
                        })
                    };
                }
            }
        }
        Some(out)
    }

    /// Adds a placed glyph's drawn bitmaps to the run: its fill, and its
    /// border (the fill's own bitmap for [`PlacedBorder::Fill`]). `None`
    /// when neither draws anything: a bitmap without pixels counts as none,
    /// and a glyph without bitmaps is left out of the run, so the next glyph
    /// sets the run's sub-pixel origin.
    fn add<B: Deref<Target = Bitmap>>(
        &mut self,
        fill: Option<PlacedBitmap<B>>,
        border: Option<PlacedBitmap<B>>,
    ) -> Option<GlyphBitmaps<B>> {
        let draws = |placed: &PlacedBitmap<B>| !placed.bitmap.data().is_empty();
        let (fill, border) = (fill.filter(draws), border.filter(draws));
        if fill.is_none() && border.is_none() {
            return None;
        }
        self.origin = Origin::Fixed(self.origin.offset());
        Some(GlyphBitmaps { fill, border })
    }
}

/// The control box of [`Shape::unit_box`], which every opaque box is drawn
/// from.
const UNIT_BOX: Rect = Rect::new(0, 0, 64, 64);

/// A bitmap placed in the frame: its [`position`](Bitmap::position) counts
/// from `origin`. The bitmap is held through `B`, a shared handle: an `Arc`,
/// or a renderer's handle to the bitmap it keeps.
#[derive(Clone, Debug)]
pub struct PlacedBitmap<B = Arc<Bitmap>> {
    /// The bitmap.
    pub bitmap: B,
    /// The whole-pixel frame position the bitmap's position counts from.
    pub origin: Vector,
}

/// The bitmaps of one glyph of a run: a fill, a border, or both.
#[derive(Clone, Debug)]
pub struct GlyphBitmaps<B = Arc<Bitmap>> {
    fill: Option<PlacedBitmap<B>>,
    border: Option<PlacedBitmap<B>>,
}

impl<B> GlyphBitmaps<B> {
    /// The glyph's fill, `None` when it draws nothing.
    pub fn fill(&self) -> Option<&PlacedBitmap<B>> {
        self.fill.as_ref()
    }

    /// The border: the stroked outline or the opaque box, or the fill's
    /// bitmap when the border rounds to nothing. `None` without a border.
    pub fn border(&self) -> Option<&PlacedBitmap<B>> {
        self.border.as_ref()
    }

    /// The glyph's place in its run: the fill's origin, or the border's
    /// without a fill.
    pub fn origin(&self) -> Vector {
        match (&self.fill, &self.border) {
            (Some(placed), _) | (None, Some(placed)) => placed.origin,
            (None, None) => Vector::default(),
        }
    }

    /// The border's origin, or the fill's without a border.
    pub fn border_origin(&self) -> Vector {
        self.border
            .as_ref()
            .map_or_else(|| self.origin(), |b| b.origin)
    }
}

#[cfg(test)]
impl GlyphBitmaps {
    /// A glyph with a fill and perhaps a border, both at the frame's origin.
    pub(crate) fn of(fill: Bitmap, border: Option<Bitmap>) -> Self {
        let placed = |bitmap| PlacedBitmap {
            bitmap: Arc::new(bitmap),
            origin: Vector::default(),
        };
        Self {
            fill: Some(placed(fill)),
            border: border.map(placed),
        }
    }
}

/// Where [`Run::render_with`] gets a placed glyph's bitmaps: drawn on the
/// spot, as [`Run::render`] draws them, or kept by a renderer between
/// frames. Each is `None` when it draws nothing.
pub trait GlyphSource {
    /// The handle the bitmaps are held through; a border that rounds to
    /// nothing holds the fill's again.
    type Bitmap: Clone + Deref<Target = Bitmap>;

    /// The fill: the glyph's `shape` under `at`.
    ///
    /// # Errors
    ///
    /// Those of [`Raster::draw`], and the source's own.
    fn fill(
        &mut self,
        raster: &mut Raster,
        shape: &Shape,
        at: Quantized,
        work: &mut WorkBudget,
    ) -> Result<Option<PlacedBitmap<Self::Bitmap>>>;

    /// The opaque box: [`Shape::unit_box`] under `at` ([`Raster::draw`]), or
    /// nothing when `at` is `None`, the box's transform being out of range.
    /// libass fetches the unit square before it places the box, so it is
    /// asked for either way.
    ///
    /// # Errors
    ///
    /// Those of [`Raster::draw`], and the source's own.
    fn opaque_box(
        &mut self,
        raster: &mut Raster,
        at: Option<Quantized>,
        work: &mut WorkBudget,
    ) -> Result<Option<PlacedBitmap<Self::Bitmap>>>;

    /// The border: `shape` stroked as `border` strokes it
    /// ([`BorderStroke::stroke`]), and placed once stroked
    /// ([`PlacedStroke::place`]).
    ///
    /// # Errors
    ///
    /// Those of [`BorderStroke::stroke`] and [`Raster::draw`], and the
    /// source's own.
    fn border(
        &mut self,
        raster: &mut Raster,
        shape: &Shape,
        border: &PlacedStroke,
        work: &mut WorkBudget,
    ) -> Result<Option<PlacedBitmap<Self::Bitmap>>>;
}

/// The bitmaps of a glyph drawn as they are asked for.
struct Drawing;

impl Drawing {
    fn placed(bitmap: Option<Bitmap>, at: Quantized) -> Option<PlacedBitmap> {
        bitmap.map(|bitmap| PlacedBitmap {
            bitmap: Arc::new(bitmap),
            origin: at.position,
        })
    }
}

impl GlyphSource for Drawing {
    type Bitmap = Arc<Bitmap>;

    fn fill(
        &mut self,
        raster: &mut Raster,
        shape: &Shape,
        at: Quantized,
        work: &mut WorkBudget,
    ) -> Result<Option<PlacedBitmap>> {
        Ok(Self::placed(raster.draw(shape, &at.transform, work)?, at))
    }

    fn opaque_box(
        &mut self,
        raster: &mut Raster,
        at: Option<Quantized>,
        work: &mut WorkBudget,
    ) -> Result<Option<PlacedBitmap>> {
        let Some(at) = at else {
            return Ok(None);
        };
        Ok(Self::placed(draw_box(raster, &at.transform, work)?, at))
    }

    fn border(
        &mut self,
        raster: &mut Raster,
        shape: &Shape,
        border: &PlacedStroke,
        work: &mut WorkBudget,
    ) -> Result<Option<PlacedBitmap>> {
        let Some(stroked) = border.stroke.stroke(raster, shape, work)? else {
            return Ok(None);
        };
        let Some(at) = border.place(&stroked) else {
            return Ok(None);
        };
        Ok(Self::placed(
            raster.draw(&stroked, &at.transform, work)?,
            at,
        ))
    }
}

impl Run {
    /// Draws one glyph of the run as libass does: places it, draws its fill
    /// and its border outline or opaque box, and adds them to the run. A
    /// glyph or border that leaves the coordinate range under its transform
    /// is not drawn, as in libass; `None` when nothing is drawn, and the
    /// glyph is then no part of the run, so the next glyph sets the run's
    /// sub-pixel origin.
    ///
    /// # Errors
    ///
    /// `Policy` when `work` or the limits run out, and the budget's errors.
    pub fn render(
        &mut self,
        raster: &mut Raster,
        request: &GlyphRequest<'_>,
        work: &mut WorkBudget,
    ) -> Result<Option<GlyphBitmaps>> {
        self.render_with(raster, request, &mut Drawing, work)
    }

    /// [`Run::render`] with the bitmaps from `source`: a renderer that keeps
    /// the bitmaps it draws hands out those it has.
    ///
    /// # Errors
    ///
    /// Those of [`Run::render`] and of `source`.
    pub fn render_with<S: GlyphSource>(
        &mut self,
        raster: &mut Raster,
        request: &GlyphRequest<'_>,
        source: &mut S,
        work: &mut WorkBudget,
    ) -> Result<Option<GlyphBitmaps<S::Bitmap>>> {
        let Some(placement) = self.place(request) else {
            return Ok(None);
        };
        let shape = request.shape;
        let fill = source.fill(raster, shape, placement.fill, work)?;
        let border = match placement.border {
            PlacedBorder::None => None,
            PlacedBorder::Fill => fill.clone(),
            PlacedBorder::Box(at) => source.opaque_box(raster, at, work)?,
            PlacedBorder::Stroke(border) => source.border(raster, shape, &border, work)?,
        };
        Ok(self.add(fill, border))
    }
}

/// The bitmap of an opaque box: [`Shape::unit_box`] under the quantised
/// `transform`, drawn from the one unit square the raster keeps.
fn draw_box(
    raster: &mut Raster,
    transform: &BitmapTransform,
    work: &mut WorkBudget,
) -> Result<Option<Bitmap>> {
    let unit_box = match raster.unit_box.take() {
        Some(unit_box) => unit_box,
        None => Shape::unit_box(&raster.budget)?,
    };
    let drawn = raster.draw(&unit_box, transform, work);
    raster.unit_box = Some(unit_box);
    drawn
}

#[cfg(test)]
mod tests {
    use triergon_core::{Budget, WorkBudget};

    use super::{FrameScale, GlyphRequest, PlacedBorder, Placement, Run};
    use crate::compat::libass::{Border, Effects};
    use crate::{Limits, Outline, Raster, Shape, Vector};

    fn placement(x: i32) -> Placement {
        Placement {
            rotation: [0.0; 3],
            shear: [0.0; 2],
            scale: [1.0, 1.0],
            shift: Vector::new(0, 0),
            ascender: 640,
            descender: 128,
            advance: 640,
            scale_fix: 1.0,
            position: Vector::new(x, 50 * 64),
            outline_scale: [1.0, 1.0],
            outline_offset: [0.0, 0.0],
        }
    }

    const FRAME: FrameScale = FrameScale {
        blur: [1.0, 1.0],
        border: [1.0, 1.0],
        pixel_aspect: 1.0,
    };

    fn square(budget: &Budget) -> Shape {
        let mut square = Outline::new(budget);
        square
            .push_rect(Vector::new(0, -640), Vector::new(640, 0))
            .unwrap();
        Shape::from_outlines(square, Outline::new(budget))
    }

    #[test]
    fn opaque_boxes_are_placed_by_the_unit_box() {
        let budget = Budget::new(1 << 20).unwrap();
        assert_eq!(*Shape::unit_box(&budget).unwrap().cbox(), super::UNIT_BOX);
    }

    #[test]
    fn an_opaque_box_is_placed_without_the_shape() {
        let budget = Budget::new(16 << 20).unwrap();
        let effects = Effects {
            border: Border::OpaqueBox {
                size: [2.0, 2.0],
                shown: true,
            },
            ..Effects::default()
        };
        let at = placement(100 * 64);
        let border = |shape: &Shape| {
            let request = GlyphRequest::new(shape, &at, &FRAME, &effects);
            Run::default().place(&request).unwrap().border
        };
        let boxed = border(&Shape::new(&budget));
        assert!(matches!(boxed, PlacedBorder::Box(Some(_))));
        assert_eq!(boxed, border(&square(&budget)));
    }

    #[test]
    fn an_unturned_glyph_is_moved_to_its_position() {
        let budget = Budget::new(1 << 20).unwrap();
        let (shape, effects) = (square(&budget), Effects::default());
        let at = placement(100 * 64);
        let request = GlyphRequest::new(&shape, &at, &FRAME, &effects);
        let left = shape.outlines()[0].min_transformed_x(request.matrix(), i32::MAX);
        assert_eq!(left, 100 * 64);
    }

    #[test]
    fn a_glyph_that_draws_nothing_leaves_the_run_to_the_next() {
        let budget = Budget::new(16 << 20).unwrap();
        let mut raster = Raster::new(&budget, Limits::default());
        let mut work = WorkBudget::new(1 << 24);
        let effects = Effects::default();
        let (empty, square) = (Shape::new(&budget), square(&budget));
        let (empty_at, square_at) = (placement(100 * 64 + 13), placement(200 * 64 + 5));
        let request = |shape, at| GlyphRequest::new(shape, at, &FRAME, &effects);
        let mut run = Run::default();
        let nothing = run.render(&mut raster, &request(&empty, &empty_at), &mut work);
        assert!(nothing.unwrap().is_none());
        let after_nothing = run.place(&request(&square, &square_at)).unwrap();
        let first = Run::default().place(&request(&square, &square_at)).unwrap();
        assert_eq!(after_nothing.fill, first.fill);
    }

    #[test]
    fn an_empty_source_bitmap_does_not_join_the_run() {
        use super::PlacedBitmap;
        use crate::Bitmap;
        use std::sync::Arc;

        let budget = Budget::new(4096).unwrap();
        let bitmap = Bitmap::new(&budget, 0, usize::MAX, &Limits::default()).unwrap();
        let fill = PlacedBitmap {
            bitmap: Arc::new(bitmap),
            origin: Vector::default(),
        };
        let mut run = Run::default();
        assert!(run.add(Some(fill.clone()), Some(fill)).is_none());
        assert_eq!(run, Run::default());
    }
}
