//! The last stage: an event's placed glyphs drawn and combined run by run,
//! through a bitmap cache and a composite cache: each glyph's fill and
//! border, then each run's fill, border and shadow composited.
//! Translated from libass 0.17.5 (see `docs/provenance.md`).

use std::ops::Deref;

use triergon_core::{Budget, BudgetVec, Result, WorkBudget};
use triergon_raster::compat::libass::{
    BorderStroke, Composite, EffectsKey, FrameScale, GlyphBitmaps, GlyphRequest, GlyphSource,
    PlacedBitmap, PlacedStroke, Run,
};
use triergon_raster::{
    Bitmap, BitmapTransform, Limits, Matrix, OUTLINE_MAX, Quantized, Raster, Shape, Vector,
};

use super::CacheLimits;
use super::cache::{Cache, CacheKey, Found};
use super::kept::Kept;
use super::outlines::{KeptOutline, Outlines};
use super::placement::{GlyphDrawing, PlacedRun, Placer, Runs};
use crate::compat::libass::COUNTS;
use crate::{Colours, Karaoke, charge};

/// Work per bitmap lookup or glyph in a composite key, before drawing.
const LOOKUP_UNITS: usize = 1;

/// The cached fill, border and shadow, relative to the current run's origin.
pub(super) type Composited = [Option<Bitmap>; 3];

#[derive(Debug)]
pub(super) struct Combined {
    pub(super) colours: Colours,
    pub(super) effect: Option<Karaoke>,
    /// The frame split for `\kf`, otherwise the syllable boundary.
    pub(super) effect_timing: i32,
    /// Bitmap positions are relative to the run's least glyph origin.
    pub(super) origin: Vector,
    pub(super) composite: Kept<Composited>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum BitmapSource {
    /// A glyph's or drawing's outline, or the unit square of opaque boxes.
    Outline(KeptOutline),
    /// The outline and stroke identify a border.
    Border(KeptOutline, BorderStroke),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct BitmapKey {
    source: BitmapSource,
    transform: BitmapTransform,
}

impl CacheKey for BitmapKey {
    type View<'a> = &'a Self;

    fn view(&self) -> &Self {
        self
    }

    fn same(a: &&Self, b: &&Self) -> bool {
        a == b
    }
}

/// A bitmap keeps its stroked border outline alive.
#[derive(Debug)]
struct KeptBitmap {
    bitmap: Bitmap,
    _drawn_from: Option<KeptOutline>,
}

/// A glyph or clip bitmap that keeps its cache entry alive.
#[derive(Clone, Debug)]
pub(super) struct SharedBitmap(Kept<KeptBitmap>);

impl Deref for SharedBitmap {
    type Target = Bitmap;

    fn deref(&self) -> &Bitmap {
        &self.0.bitmap
    }
}

/// Bitmap keys and origins within the composite. The keys keep outlines
/// alive while allowing the bitmaps to leave their cache.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct GlyphRef {
    fill: Option<BitmapKey>,
    border: Option<BitmapKey>,
    origin: Vector,
    border_origin: Vector,
}

#[derive(Debug)]
struct RunKey {
    effects: EffectsKey,
    glyphs: BudgetVec<GlyphRef>,
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct RunView<'a> {
    effects: EffectsKey,
    glyphs: &'a [GlyphRef],
}

impl RunKey {
    /// Adopts the glyph storage only when its capacity fits the kept key.
    fn taking(effects: EffectsKey, glyphs: &mut BudgetVec<GlyphRef>) -> Result<Self> {
        let budget = glyphs.budget().clone();
        let mut glyphs = std::mem::replace(glyphs, BudgetVec::new(&budget));
        glyphs.try_shrink_to(glyphs.len())?;
        Ok(Self { effects, glyphs })
    }
}

impl CacheKey for RunKey {
    type View<'a> = RunView<'a>;

    fn view(&self) -> RunView<'_> {
        RunView {
            effects: self.effects,
            glyphs: &self.glyphs,
        }
    }

    fn same(a: &RunView<'_>, b: &RunView<'_>) -> bool {
        a.effects == b.effects && a.glyphs == b.glyphs
    }
}

#[cfg(test)]
impl RunKey {
    fn view_of(effects: EffectsKey, glyphs: &[GlyphRef]) -> RunView<'_> {
        RunView { effects, glyphs }
    }
}

#[derive(Debug)]
struct Drawn {
    bitmaps: GlyphBitmaps<SharedBitmap>,
    fill: Option<BitmapKey>,
    border: Option<BitmapKey>,
}

#[derive(Debug)]
pub(super) struct Painter {
    raster: Raster,
    bitmaps: Bitmaps,
    composites: Cache<RunKey, Composited>,
    drawn: BudgetVec<Drawn>,
    /// Glyph keys move into the cache with a new composite.
    glyphs: BudgetVec<GlyphRef>,
}

impl Painter {
    pub(super) fn new(budget: &Budget, limits: Limits) -> Self {
        Self {
            raster: Raster::new(budget, limits),
            bitmaps: Bitmaps {
                budget: budget.clone(),
                cache: Cache::new(budget),
            },
            composites: Cache::new(budget),
            drawn: BudgetVec::new(budget),
            glyphs: BudgetVec::new(budget),
        }
    }

    /// At a frame boundary only the previous images hold cache entries.
    pub(super) fn cut(&mut self, limits: &CacheLimits) {
        self.composites.cut(limits.composite_bytes);
        self.bitmaps.cache.cut(limits.bitmap_bytes);
    }

    pub(super) fn settle(&mut self) {
        self.composites.settle();
        self.bitmaps.cache.settle();
    }

    /// Draws a vector clip through the bitmap cache. Returns an empty bitmap
    /// for an empty drawing and `None` for an invalid transform.
    pub(super) fn draw_shape(
        &mut self,
        outline: &KeptOutline,
        matrix: &Matrix,
        work: &mut WorkBudget,
    ) -> Result<Option<PlacedBitmap<SharedBitmap>>> {
        let Some(at) = Quantized::standalone(&outline.shape, matrix) else {
            return Ok(None);
        };
        let key = BitmapKey {
            source: BitmapSource::Outline(outline.clone()),
            transform: at.transform,
        };
        let raster = &mut self.raster;
        self.bitmaps
            .get(raster, &key, &outline.shape, None, at, work)
            .map(Some)
    }

    pub(super) fn draw(
        &mut self,
        runs: &Runs,
        placer: &Placer<'_>,
        frame: &FrameScale,
        outlines: &mut Outlines,
        out: &mut BudgetVec<Combined>,
        work: &mut WorkBudget,
    ) -> Result<()> {
        out.clear();
        let drawn = self.draw_runs(runs, placer, frame, outlines, out, work);
        // A run's glyph bitmaps are let go once it is composited, and the
        // key's when it has been looked up.
        self.drawn.clear();
        self.glyphs.clear();
        drawn?;
        super::fit(&mut self.drawn)?;
        super::fit(&mut self.glyphs)
    }

    fn draw_runs(
        &mut self,
        runs: &Runs,
        placer: &Placer<'_>,
        frame: &FrameScale,
        outlines: &mut Outlines,
        out: &mut BudgetVec<Combined>,
        work: &mut WorkBudget,
    ) -> Result<()> {
        for (placed, glyphs) in runs.iter() {
            self.drawn.clear();
            let mut run = Run::default();
            let mut leftmost_x = OUTLINE_MAX;
            for glyph in glyphs.iter().filter_map(|g| placer.glyph(g)) {
                let request = glyph.request(frame);
                leftmost_x = glyph.leftmost_x(&request, leftmost_x);
                if let Some(drawn) = self.draw_glyph(&glyph, &request, outlines, &mut run, work)? {
                    self.drawn.try_push(drawn).map_err(|e| e.error)?;
                }
            }
            self.finish(placed, leftmost_x, frame, out, work)?;
            self.drawn.clear();
            self.bitmaps.cache.settle();
        }
        Ok(())
    }

    fn draw_glyph(
        &mut self,
        glyph: &GlyphDrawing<'_>,
        request: &GlyphRequest<'_>,
        outlines: &mut Outlines,
        run: &mut Run,
        work: &mut WorkBudget,
    ) -> Result<Option<Drawn>> {
        let mut source = CachedBitmaps {
            bitmaps: &mut self.bitmaps,
            outlines,
            glyph: glyph.outline,
            fill: None,
            border: None,
        };
        let Some(bitmaps) = run.render_with(&mut self.raster, request, &mut source, work)? else {
            return Ok(None);
        };
        // A border that rounds to nothing is the fill's own bitmap.
        let border = match (bitmaps.fill(), bitmaps.border()) {
            (Some(fill), Some(border)) if Kept::ptr_eq(&fill.bitmap.0, &border.bitmap.0) => {
                source.fill.clone()
            }
            _ => source.border,
        };
        Ok(Some(Drawn {
            bitmaps,
            fill: source.fill,
            border,
        }))
    }

    fn finish(
        &mut self,
        placed: &PlacedRun,
        leftmost_x: i32,
        frame: &FrameScale,
        out: &mut BudgetVec<Combined>,
        work: &mut WorkBudget,
    ) -> Result<()> {
        let drawn = self.drawn.as_mut_slice();
        let Some(origin) = Composite::origin_of(drawn.iter().map(|d| &d.bitmaps)) else {
            return Ok(());
        };
        let effect_timing = placed.effect_timing(leftmost_x, frame.pixel_aspect);
        charge(work, LOOKUP_UNITS.saturating_mul(drawn.len()))?;
        let glyphs = &mut self.glyphs;
        glyphs.clear();
        glyphs.try_reserve_exact(drawn.len())?;
        // The keys move to the composite's key: the glyphs' bitmaps are let
        // go once the run is composited.
        for glyph in drawn.iter_mut() {
            glyphs
                .try_push(GlyphRef {
                    fill: glyph.fill.take(),
                    border: glyph.border.take(),
                    origin: glyph.bitmaps.origin().offset_from(origin),
                    border_origin: glyph.bitmaps.border_origin().offset_from(origin),
                })
                .map_err(|e| e.error)?;
        }
        let effects = placed.effects.key(frame);
        let view = RunView {
            effects,
            glyphs: &self.glyphs,
        };
        let composite = if let Some(Found::Value(composite)) = self.composites.get(view) {
            composite
        } else {
            let bitmaps = drawn.iter().map(|d| &d.bitmaps);
            let Composite {
                fill,
                border,
                shadow,
                ..
            } = Composite::new(&mut self.raster, &placed.effects, frame, bitmaps, work)?;
            let composite = [fill, border, shadow];
            let size = COUNTS.composite(drawn.len(), composite.iter().flatten().map(pixels).sum());
            let key = RunKey::taking(effects, &mut self.glyphs)?;
            self.composites.insert(key, composite, size)?
        };
        out.try_push(Combined {
            colours: placed.colours,
            effect: placed.effect,
            effect_timing,
            origin,
            composite,
        })
        .map_err(|e| e.error)?;
        Ok(())
    }
}

struct CachedBitmaps<'a> {
    bitmaps: &'a mut Bitmaps,
    outlines: &'a mut Outlines,
    glyph: &'a KeptOutline,
    fill: Option<BitmapKey>,
    border: Option<BitmapKey>,
}

impl GlyphSource for CachedBitmaps<'_> {
    type Bitmap = SharedBitmap;

    fn fill(
        &mut self,
        raster: &mut Raster,
        shape: &Shape,
        at: Quantized,
        work: &mut WorkBudget,
    ) -> Result<Option<PlacedBitmap<SharedBitmap>>> {
        let key = BitmapKey {
            source: BitmapSource::Outline(self.glyph.clone()),
            transform: at.transform,
        };
        let found = self.bitmaps.drawn(raster, &key, shape, None, at, work)?;
        self.fill = found.is_some().then_some(key);
        Ok(found)
    }

    fn opaque_box(
        &mut self,
        raster: &mut Raster,
        at: Option<Quantized>,
        work: &mut WorkBudget,
    ) -> Result<Option<PlacedBitmap<SharedBitmap>>> {
        // libass looks the unit square up before it places the box.
        let unit_box = self.outlines.unit_box()?;
        let Some(at) = at else {
            return Ok(None);
        };
        let key = BitmapKey {
            source: BitmapSource::Outline(unit_box.clone()),
            transform: at.transform,
        };
        let shape = &unit_box.shape;
        let found = self.bitmaps.drawn(raster, &key, shape, None, at, work)?;
        self.border = found.is_some().then_some(key);
        Ok(found)
    }

    fn border(
        &mut self,
        raster: &mut Raster,
        _shape: &Shape,
        placed: &PlacedStroke,
        work: &mut WorkBudget,
    ) -> Result<Option<PlacedBitmap<SharedBitmap>>> {
        let stroke = placed.stroke();
        let Some(border) = self.outlines.border(self.glyph, stroke, raster, work)? else {
            return Ok(None);
        };
        let Some(at) = placed.place(&border.shape) else {
            return Ok(None);
        };
        let key = BitmapKey {
            source: BitmapSource::Border(self.glyph.clone(), stroke),
            transform: at.transform,
        };
        let shape = &border.shape;
        let found = self
            .bitmaps
            .drawn(raster, &key, shape, Some(&border), at, work)?;
        self.border = found.is_some().then_some(key);
        Ok(found)
    }
}

#[derive(Debug)]
struct Bitmaps {
    budget: Budget,
    cache: Cache<BitmapKey, KeptBitmap>,
}

impl Bitmaps {
    /// Empty rasters have a cache entry too.
    fn get(
        &mut self,
        raster: &mut Raster,
        key: &BitmapKey,
        shape: &Shape,
        drawn_from: Option<&KeptOutline>,
        at: Quantized,
        work: &mut WorkBudget,
    ) -> Result<PlacedBitmap<SharedBitmap>> {
        charge(work, LOOKUP_UNITS)?;
        let kept = if let Some(Found::Value(kept)) = self.cache.get(key) {
            kept
        } else {
            let bitmap = match raster.draw(shape, &at.transform, work)? {
                Some(bitmap) => bitmap,
                // libass keeps a bitmap without pixels.
                None => Bitmap::new(&self.budget, 0, 0, &Limits::default())?,
            };
            let [first, second] = shape.outlines();
            let points = first.points().len().saturating_add(second.points().len());
            let segments = first
                .segments()
                .len()
                .saturating_add(second.segments().len());
            let size = COUNTS.bitmap(pixels(&bitmap), points, segments);
            let kept = KeptBitmap {
                bitmap,
                _drawn_from: drawn_from.cloned(),
            };
            self.cache.insert(key.clone(), kept, size)?
        };
        Ok(PlacedBitmap {
            bitmap: SharedBitmap(kept),
            origin: at.position,
        })
    }

    /// A glyph with no covered pixels contributes no bitmap.
    fn drawn(
        &mut self,
        raster: &mut Raster,
        key: &BitmapKey,
        shape: &Shape,
        drawn_from: Option<&KeptOutline>,
        at: Quantized,
        work: &mut WorkBudget,
    ) -> Result<Option<PlacedBitmap<SharedBitmap>>> {
        let found = self.get(raster, key, shape, drawn_from, at, work)?;
        Ok((found.bitmap.width() != 0).then_some(found))
    }
}

fn pixels(bitmap: &Bitmap) -> usize {
    bitmap.stride().saturating_mul(bitmap.height())
}

#[cfg(test)]
mod tests {
    use triergon_core::{Budget, BudgetVec};
    use triergon_raster::Vector;
    use triergon_raster::compat::libass::{Border, Effects, FrameScale, Shadow};

    use super::{CacheKey, EffectsKey, GlyphRef, RunKey};

    fn glyph(border_origin: i32) -> GlyphRef {
        GlyphRef {
            fill: None,
            border: None,
            origin: Vector::new(0, 0),
            border_origin: Vector::new(border_origin, 0),
        }
    }

    #[test]
    fn a_key_keeps_no_more_than_it_holds() {
        let budget = Budget::new(1 << 20).unwrap();
        let mut glyphs = BudgetVec::new(&budget);
        for _ in 0..500 {
            glyphs.try_push(glyph(0)).unwrap();
        }
        // A long run was looked up; the next is one glyph, made anew.
        glyphs.clear();
        glyphs.try_push(glyph(0)).unwrap();
        let key = RunKey::taking(EffectsKey::default(), &mut glyphs).unwrap();
        assert_eq!(key.glyphs.capacity(), 1);
        assert_eq!(glyphs.capacity(), 0);
    }

    #[test]
    fn keys_tell_apart_what_composites_tell_apart() {
        let frame = FrameScale {
            blur: [1.0, 1.0],
            border: [1.0, 1.0],
            pixel_aspect: 1.0,
        };
        let plain = Effects {
            border: Border::Outline {
                size: [2.0, 2.0],
                keeps_fill: false,
            },
            ..Effects::default()
        };
        let variants = [
            Effects { be: 1, ..plain },
            Effects { blur: 2.0, ..plain },
            Effects {
                shadow: Shadow {
                    offset: [2.0, 2.0],
                    keeps_fill: true,
                },
                ..plain
            },
        ];
        let glyphs = [glyph(0)];
        let key = |effects: &Effects, glyphs| RunKey::view_of(effects.key(&frame), glyphs);
        for variant in &variants {
            assert!(!RunKey::same(&key(&plain, &glyphs), &key(variant, &glyphs)));
        }
        // Glyphs whose borders sit elsewhere in the run.
        let moved = [glyph(1)];
        assert!(!RunKey::same(&key(&plain, &glyphs), &key(&plain, &moved)));
        assert!(RunKey::same(
            &key(&plain, &glyphs),
            &key(&plain, &[glyph(0)])
        ));
    }
}
