//! Combining a run's glyph bitmaps into its fill, border and shadow bitmaps:
//! blur, `\be`, the border's subtraction of the fill and the sub-pixel shadow.
//! Translated from libass 0.17.5 (see `docs/provenance.md`).

use std::ops::Deref;

use triergon_core::{Error, Result, WorkBudget};

use super::glyph::{FrameScale, GlyphBitmaps, PlacedBitmap};
use crate::bitmap::Bitmap;
use crate::fp;
use crate::geometry::{Vector, pixels_26_6, round_ties_even_i32};
use crate::limits::{charge, row_work};
use crate::raster::Raster;
use crate::transform::POSITION_PRECISION;

/// Blur error as a fraction of the full range.
const BLUR_PRECISION: f64 = 1.0 / 256.0;
/// Quantised blur steps per (64 · radius) unit.
const BLUR_SCALE: f64 = 64.0 * BLUR_PRECISION / POSITION_PRECISION;

/// A run's border (`\bord`, `\xbord`, `\ybord` and `BorderStyle`), and how
/// it combines with the fill. Every glyph of the run is drawn with it, and
/// the run is composed under it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Border {
    /// The run has no border.
    #[default]
    None,
    /// Stroked outlines (`\bord` style 1). A border that rounds to nothing
    /// takes the glyph's own bitmap. With `keeps_fill` the border also covers
    /// the fill's area, which libass leaves when the fill and karaoke colours
    /// are opaque and nothing fades; otherwise the fill is taken out of it
    /// where the fill shows through.
    Outline {
        /// `\xbord` and `\ybord` in script pixels, before the frame's border
        /// scale.
        size: [f64; 2],
        /// The border keeps its coverage under the fill.
        keeps_fill: bool,
    },
    /// Opaque boxes (`\bord` style 3) around each glyph's
    /// [`advance`](super::Placement::advance) and height, `size` beyond them,
    /// which cover the fill's area. With `shown` (a nonzero `\bord`) the box
    /// is the border and the shadow is a copy of it; otherwise the box is the
    /// shadow alone, drawn only when the run casts one.
    OpaqueBox {
        /// `\xbord` and `\ybord` in script pixels, before the frame's border
        /// scale; the box reaches at least a pixel beyond the advance and the
        /// height before the transform.
        size: [f64; 2],
        /// The box is drawn as the border too.
        shown: bool,
    },
}

/// A run's shadow (`\xshad`, `\yshad`), cast when either offset is nonzero.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Shadow {
    /// The offset in script pixels, before the frame's border scale.
    pub offset: [f64; 2],
    /// The shadow also covers the fill's area, which libass leaves for a fill
    /// that is not fully transparent, `\kf` and `\ko` karaoke and opaque
    /// boxes; otherwise the fill is taken out of it. Without a border, a
    /// shadow that does not keep the fill would be empty and is not cast.
    pub keeps_fill: bool,
}

/// The effects of a run, as its style and override tags set them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Effects {
    /// The border, and how it combines with the fill.
    pub border: Border,
    /// The shadow.
    pub shadow: Shadow,
    /// `\blur` radius in script pixels, before the frame's blur scale.
    pub blur: f64,
    /// `\be` passes.
    pub be: u32,
}

impl Effects {
    /// What identifies the composite of these effects in a frame scaled by
    /// `frame`: the blur and the shadow offset quantised as libass quantises
    /// them. Equal glyph bitmaps at equal places compose into equal bitmaps
    /// under equal keys, as libass's composite cache finds them.
    pub fn key(&self, frame: &FrameScale) -> EffectsKey {
        EffectsKey(Filter::new(self, frame))
    }

    /// Whether the run casts a shadow: its offset is nonzero, and it has a
    /// border or a shadow that keeps the fill, as an opaque box's always
    /// does. An opaque box that is not [`shown`](Border::OpaqueBox) is drawn
    /// only then.
    pub(crate) fn casts_shadow(&self) -> bool {
        CastShadow::new(self).is_some()
    }
}

/// What identifies a run's effects in a frame; see [`Effects::key`]. The
/// default is the key of no effects in an unscaled frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct EffectsKey(Filter);

/// A [`Border`] without its size, which the glyph bitmaps already show.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum BorderKind {
    #[default]
    None,
    Outline {
        keeps_fill: bool,
    },
    OpaqueBox {
        shown: bool,
    },
}

impl BorderKind {
    fn of(border: Border) -> Self {
        match border {
            Border::None => Self::None,
            Border::Outline { keeps_fill, .. } => Self::Outline { keeps_fill },
            Border::OpaqueBox { shown, .. } => Self::OpaqueBox { shown },
        }
    }

    /// Whether the border covers the fill's area too.
    fn keeps_fill(self) -> bool {
        match self {
            Self::None => false,
            Self::Outline { keeps_fill } => keeps_fill,
            Self::OpaqueBox { .. } => true,
        }
    }
}

/// The shadow of a run that casts one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct CastShadow<T> {
    offset: T,
    /// The shadow covers the fill's area too.
    keeps_fill: bool,
}

impl CastShadow<[f64; 2]> {
    /// The shadow of `effects`, its offset in script pixels; see
    /// [`Effects::casts_shadow`].
    fn new(effects: &Effects) -> Option<Self> {
        let Shadow { offset, keeps_fill } = effects.shadow;
        let keeps_fill = keeps_fill || matches!(effects.border, Border::OpaqueBox { .. });
        let shows = keeps_fill || matches!(effects.border, Border::Outline { .. });
        let moves = offset.iter().any(|&distance| distance != 0.0);
        (moves && shows).then_some(Self { offset, keeps_fill })
    }
}

/// The post-processing of a run with its blur and shadow quantised: what
/// libass keys its composites by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
struct Filter {
    border: BorderKind,
    /// The shadow, its offset 26.6 and rounded to the blur's resolution.
    shadow: Option<CastShadow<Vector>>,
    be: u32,
    /// Quantised Gaussian blur (x and y).
    blur: [i32; 2],
}

impl Filter {
    /// The filter of a run with `effects` in a frame scaled by `frame`: the blur
    /// under its blur scale, the shadow under its border scale.
    fn new(effects: &Effects, frame: &FrameScale) -> Self {
        let radius_scale = 2.0 / 256.0f64.ln().sqrt();
        let radius = effects.blur;
        let (blur_x, mask_x) = quantize_blur(radius * (frame.blur[0] * radius_scale));
        let (blur_y, mask_y) = quantize_blur(radius * (frame.blur[1] * radius_scale));
        let snap = |v: f64, mask: i32| (pixels_26_6(v).wrapping_add(mask >> 1)) & !mask;
        let shadow = CastShadow::new(effects).map(|shadow| CastShadow {
            offset: Vector::new(
                snap(shadow.offset[0] * frame.border[0], mask_x),
                snap(shadow.offset[1] * frame.border[1], mask_y),
            ),
            keeps_fill: shadow.keeps_fill,
        });
        Self {
            border: BorderKind::of(effects.border),
            shadow,
            be: effects.be,
            blur: [blur_x, blur_y],
        }
    }

    /// The Gaussian variances (x and y, pixels²) the quantised blur stands for.
    fn variances(&self) -> [f64; 2] {
        self.blur.map(restore_blur)
    }
}

/// The quantised blur index of `radius` (1/64 pixel units scaled), and the
/// mask of shadow offset bits below its resolution.
fn quantize_blur(radius: f64) -> (i32, i32) {
    let radius = radius * BLUR_SCALE;
    let (_, order) = fp::frexp((1.0 + radius) * (POSITION_PRECISION / 2.0));
    (
        round_ties_even_i32(radius.ln_1p() / BLUR_PRECISION),
        shadow_mask(order),
    )
}

/// `(1 << order) - 1` in unsigned 32 bits. C leaves a shift of 32 or more
/// undefined; this is what 32-bit ARM computes, whose register shifts use the
/// low byte of the amount and give 0 from 32 on, so the mask is then all ones.
/// AArch64 and x86 wrap the amount modulo 32 instead. Only blur radii beyond
/// 2³⁰ pixels reach an order of 32.
fn shadow_mask(order: i32) -> i32 {
    let amount = order as u32 & 0xFF;
    let power = if amount < 32 { 1u32 << amount } else { 0 };
    power.wrapping_sub(1) as i32
}

fn restore_blur(quantized: i32) -> f64 {
    let sigma = (BLUR_PRECISION * f64::from(quantized)).exp_m1() / BLUR_SCALE;
    sigma * sigma
}

/// The padding `\be` needs around a bitmap.
fn be_padding(be: u32) -> u32 {
    match be {
        0..=3 => be,
        4..=7 => 4,
        _ => 5,
    }
}

/// A run's composited bitmaps, placed against the run's origin.
#[derive(Debug, Default)]
pub struct Composite {
    /// The whole-pixel frame position the bitmaps'
    /// [`position`](Bitmap::position)s count from: the least
    /// [`origin`](GlyphBitmaps::origin) of the run's glyphs.
    pub origin: Vector,
    /// The summed glyph fills, blurred only without a stroked border.
    pub fill: Option<Bitmap>,
    /// The summed and blurred borders, the fill taken out unless the border
    /// keeps it; `None` when an opaque box is the shadow alone.
    pub border: Option<Bitmap>,
    /// The shadow, moved by the shadow offset: a copy of the border (the fill
    /// taken out unless the shadow keeps it), the opaque box, or a copy of the
    /// fill without a border.
    pub shadow: Option<Bitmap>,
}

impl Composite {
    /// The [`origin`](Composite::origin) the composite of `glyphs` has: the
    /// least x and the least y of their [`origin`](GlyphBitmaps::origin)s.
    /// `None` without glyphs. A renderer that keeps composites needs it to
    /// place a run's glyphs in the run before the composite exists.
    pub fn origin_of<'g, B: 'g>(
        glyphs: impl IntoIterator<Item = &'g GlyphBitmaps<B>>,
    ) -> Option<Vector> {
        glyphs
            .into_iter()
            .map(GlyphBitmaps::origin)
            .reduce(|a, b| Vector::new(a.x.min(b.x), a.y.min(b.y)))
    }

    /// Combines the glyphs of a run, in the order
    /// [`Run::render`](super::Run::render) drew them, under `effects` in a
    /// frame scaled by `frame`, as libass composites a run: fills and borders
    /// summed (one bitmap without `\be` is copied), blurred, the fill taken
    /// out of the border where it shows through, and the shadow copied from
    /// the border or fill and moved. Without glyphs the composite is empty.
    ///
    /// # Errors
    ///
    /// `Policy` when `work` or the limits run out, and the budget's errors.
    pub fn new<'g, I, B>(
        raster: &mut Raster,
        effects: &Effects,
        frame: &FrameScale,
        glyphs: I,
        work: &mut WorkBudget,
    ) -> Result<Composite>
    where
        I: IntoIterator<Item = &'g GlyphBitmaps<B>>,
        I::IntoIter: Clone,
        B: Deref<Target = Bitmap> + 'g,
    {
        let glyphs = glyphs.into_iter();
        let Some(origin) = Self::origin_of(glyphs.clone()) else {
            return Ok(Composite::default());
        };
        let filter = Filter::new(effects, frame);
        let pad = be_padding(filter.be);
        let placed = |bitmap: fn(&GlyphBitmaps<B>) -> Option<&PlacedBitmap<B>>| {
            glyphs.clone().filter_map(move |g| {
                let placed = bitmap(g)?;
                Some((&*placed.bitmap, placed.origin.offset_from(origin)))
            })
        };
        let mut fill = combine(raster, placed(GlyphBitmaps::fill), pad, work)?;
        let mut border = combine(raster, placed(GlyphBitmaps::border), pad, work)?;
        let variance = filter.variances();
        if !matches!(filter.border, BorderKind::Outline { .. })
            && let Some(fill) = &mut fill
        {
            raster
                .blur
                .apply(fill, filter.be, variance, &raster.limits, work)?;
        }
        if let Some(border) = &mut border {
            raster
                .blur
                .apply(border, filter.be, variance, &raster.limits, work)?;
        }
        let subtract = |border: &mut Option<Bitmap>, fill: &Option<Bitmap>| {
            if let (Some(border), Some(fill)) = (border.as_mut(), fill) {
                border.subtract_fill(fill);
            }
        };
        let border_keeps_fill = filter.border.keeps_fill();
        let shadow_keeps_fill = filter.shadow.is_some_and(|shadow| shadow.keeps_fill);
        // The fill leaves the border before the shadow is copied from it, or
        // after when the shadow alone keeps the fill.
        if !border_keeps_fill && !shadow_keeps_fill {
            subtract(&mut border, &fill);
        }
        let mut shadow = None;
        if let Some(CastShadow { offset, .. }) = filter.shadow {
            let clone =
                |b: &Option<Bitmap>| b.as_ref().map(|b| b.try_clone(&raster.budget)).transpose();
            shadow = match filter.border {
                BorderKind::None => clone(&fill)?,
                BorderKind::OpaqueBox { shown: false } => border.take(),
                BorderKind::Outline { .. } | BorderKind::OpaqueBox { shown: true } => {
                    let mut shadow = clone(&border)?;
                    if border_keeps_fill && !shadow_keeps_fill {
                        subtract(&mut shadow, &fill);
                    }
                    shadow
                }
            };
            if let Some(shadow) = &mut shadow {
                shadow.shift_by(offset);
            }
        }
        if !border_keeps_fill && shadow_keeps_fill {
            subtract(&mut border, &fill);
        }
        Ok(Composite {
            origin,
            fill,
            border,
            shadow,
        })
    }
}

/// Sums the placed bitmaps into one, padded by `pad` pixels. The sum's
/// rows and those of every bitmap added into it are charged to `work`
/// before the sum is allocated; a sum beyond libass's bound is not drawn.
fn combine<'b>(
    raster: &Raster,
    parts: impl Iterator<Item = (&'b Bitmap, Vector)> + Clone,
    pad: u32,
    work: &mut WorkBudget,
) -> Result<Option<Bitmap>> {
    // Positions are the run's own, so they fit; 64 bits keep hostile ones
    // from overflowing.
    let (mut x_min, mut y_min, mut x_max, mut y_max) = (i64::MAX, i64::MAX, i64::MIN, i64::MIN);
    let mut count = 0;
    let mut added = 0u64;
    let mut last = None;
    for (bitmap, pos) in parts.clone() {
        let x = i64::from(pos.x) + i64::from(bitmap.position.x);
        let y = i64::from(pos.y) + i64::from(bitmap.position.y);
        (x_min, y_min) = (x_min.min(x), y_min.min(y));
        x_max = x_max.max(x + bitmap.width() as i64);
        y_max = y_max.max(y + bitmap.height() as i64);
        count += 1;
        added = added.saturating_add(row_work(bitmap.width(), bitmap.height()));
        last = Some((bitmap, pos));
    }
    let Some((last, last_pos)) = last else {
        return Ok(None);
    };
    if pad == 0 && count == 1 {
        charge(work, added)?;
        let mut copy = last.try_clone(&raster.budget)?;
        copy.position.x = copy.position.x.wrapping_add(last_pos.x);
        copy.position.y = copy.position.y.wrapping_add(last_pos.y);
        return Ok(Some(copy));
    }
    let pad = i64::from(pad);
    let (left, top) = (x_min - pad, y_min - pad);
    let (Ok(left), Ok(top)) = (i32::try_from(left), i32::try_from(top)) else {
        return Ok(None);
    };
    let width = usize::try_from(x_max - x_min + 2 * pad).unwrap_or(usize::MAX);
    let height = usize::try_from(y_max - y_min + 2 * pad).unwrap_or(usize::MAX);
    match Bitmap::stride_within(width, height, &raster.limits) {
        Ok(_) => {}
        Err(Error::Limit { .. }) => return Ok(None),
        Err(error) => return Err(error),
    }
    charge(work, row_work(width, height).saturating_add(added))?;
    let mut out = Bitmap::new(&raster.budget, width, height, &raster.limits)?;
    out.position = Vector::new(left, top);
    for (bitmap, pos) in parts {
        let x = i64::from(pos.x) + i64::from(bitmap.position.x) - i64::from(left);
        let y = i64::from(pos.y) + i64::from(bitmap.position.y) - i64::from(top);
        out.add(bitmap, x as i32, y as i32);
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::{
        Border, Composite, Effects, Shadow, be_padding, quantize_blur, restore_blur, shadow_mask,
    };
    use crate::compat::libass::{FrameScale, GlyphBitmaps};
    use crate::{Bitmap, Limits, Raster, Vector};
    use triergon_core::{Budget, WorkBudget};

    #[test]
    fn glyphs_as_far_apart_as_positions_reach_compose_into_nothing() {
        let budget = Budget::new(1 << 20).unwrap();
        let glyph = |at| {
            let mut bitmap = Bitmap::new(&budget, 4, 4, &Limits::default()).unwrap();
            bitmap.position = Vector::new(at, at);
            GlyphBitmaps::of(bitmap, None)
        };
        let frame = FrameScale {
            blur: [1.0, 1.0],
            border: [1.0, 1.0],
            pixel_aspect: 1.0,
        };
        let composite = Composite::new(
            &mut Raster::new(&budget, Limits::default()),
            &Effects::default(),
            &frame,
            &[glyph(i32::MIN), glyph(i32::MAX)],
            &mut WorkBudget::new(1 << 20),
        )
        .unwrap();
        assert!(composite.fill.is_none());
    }

    #[test]
    fn the_fill_leaves_what_does_not_keep_it() {
        const SIZE: [f64; 2] = [2.0; 2];
        let outline = |keeps_fill| Border::Outline {
            size: SIZE,
            keeps_fill,
        };
        let opaque_box = |shown| Border::OpaqueBox { size: SIZE, shown };
        let budget = Budget::new(1 << 20).unwrap();
        let pixel = |value| {
            let mut bitmap = Bitmap::new(&budget, 1, 1, &Limits::default()).unwrap();
            bitmap.rows_mut().for_each(|row| row.fill(value));
            bitmap
        };
        let frame = FrameScale {
            blur: [1.0; 2],
            border: [1.0; 2],
            pixel_aspect: 1.0,
        };
        // Each border, whether the shadow keeps the fill if one is cast, and
        // the border and shadow of a fill of 100 under a border of 200.
        for (border, shadow, expected) in [
            (outline(false), None, [Some(150), None]),
            (outline(true), None, [Some(200), None]),
            (outline(false), Some(false), [Some(150), Some(150)]),
            (outline(false), Some(true), [Some(150), Some(200)]),
            (outline(true), Some(false), [Some(200), Some(150)]),
            (outline(true), Some(true), [Some(200), Some(200)]),
            (opaque_box(true), Some(false), [Some(200), Some(200)]),
            (opaque_box(false), Some(false), [None, Some(200)]),
            (Border::None, Some(true), [None, Some(100)]),
            (Border::None, Some(false), [None, None]),
        ] {
            let effects = Effects {
                border,
                shadow: Shadow {
                    offset: [if shadow.is_some() { 2.0 } else { 0.0 }, 0.0],
                    keeps_fill: shadow.unwrap_or_default(),
                },
                ..Effects::default()
            };
            assert_eq!(effects.casts_shadow(), expected[1].is_some(), "{effects:?}");
            let glyph = GlyphBitmaps::of(pixel(100), (border != Border::None).then(|| pixel(200)));
            let composite = Composite::new(
                &mut Raster::new(&budget, Limits::default()),
                &effects,
                &frame,
                &[glyph],
                &mut WorkBudget::new(1 << 20),
            )
            .unwrap();
            let value = |bitmap: &Option<Bitmap>| bitmap.as_ref().map(|b| b.data()[0]);
            let combined = [&composite.border, &composite.shadow].map(value);
            assert_eq!(combined, expected, "{effects:?}");
        }
    }

    #[test]
    fn blur_quantisation_round_trips_closely() {
        for radius in [0.5, 2.0, 10.0, 100.0] {
            let r = radius * 64.0;
            let (q, _) = quantize_blur(r);
            let sigma = restore_blur(q).sqrt();
            assert!((sigma - r).abs() / r < 0.01, "{radius}: {sigma}");
        }
        assert_eq!(quantize_blur(0.0), (0, 7));
    }

    #[test]
    fn the_shadow_mask_shift_is_32_bit_arms() {
        assert_eq!(
            [3, 31, 32, 255, 256, -1].map(shadow_mask),
            [7, i32::MAX, -1, -1, 0, -1]
        );
    }

    #[test]
    fn be_padding_saturates() {
        assert_eq!([0, 3, 4, 7, 8, 100].map(be_padding), [0, 3, 4, 4, 5, 5]);
    }
}
