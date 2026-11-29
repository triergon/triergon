# triergon-raster

The outline and bitmap stages of an ASS subtitle renderer, matching libass
0.17.5 bit for bit: glyph outlines in 26.6 fixed point, their 3D transform and
its quantisation, border stroking, the tile rasteriser, `\blur` and `\be`, the
composition of a run's fill, border and shadow bitmaps, and rectangle clipping
into image parts. It depends on [`triergon-core`](../core) for `Budget`,
`WorkBudget` and errors, and takes glyph outlines in the point form of
[`triergon-font`](../font). Fonts, shaping, layout and ASS parsing belong to
other crates.

## Usage

A `Raster` holds the scratch every stage reuses. Each stage takes the
`WorkBudget` of the frame it belongs to, so one budget bounds all the work of a
frame.

```rust
use triergon_core::{Budget, WorkBudget};
use triergon_font::{OutlinePoint, Point, PointKind};
use triergon_raster::compat::libass::{
    Border, Composite, Effects, FrameScale, GlyphRequest, Placement, Run, Shadow,
};
use triergon_raster::{Limits, Outline, Raster, Shape, Vector};

let budget = Budget::new(64 << 20)?;
let mut raster = Raster::new(&budget, Limits::default());
let mut work = WorkBudget::new(1 << 28);

// A glyph outline as a font gives it at a size: 26.6, y up, tagged points.
let on = |x, y| OutlinePoint { point: Point::new(x, y), kind: PointKind::On };
let points = [on(0, 0), on(640, 0), on(640, 640), on(0, 640)];
let mut outline = Outline::new(&budget);
outline.push_glyph(&points, &[4])?;
let shape = Shape::from_outlines(outline, Outline::new(&budget));

// One glyph at (100, 50) pixels, rotated by \frz15.
let placement = Placement {
    rotation: [0.0, 0.0, 15.0],
    shear: [0.0, 0.0],
    scale: [1.0, 1.0],
    shift: Vector::new(0, 0),
    ascender: 640,
    descender: 0,
    position: Vector::new(100 * 64, 50 * 64),
    advance: 640,
    scale_fix: 1.0,
    outline_scale: [1.0, 1.0],
    outline_offset: [0.0, 0.0],
};
let frame = FrameScale { blur: [1.0, 1.0], border: [1.0, 1.0], pixel_aspect: 1.0 };

// Its run has a 2 pixel border, a shadow and \blur1.
let effects = Effects {
    border: Border::Outline { size: [2.0, 2.0], keeps_fill: false },
    shadow: Shadow { offset: [2.0, 2.0], keeps_fill: true },
    blur: 1.0,
    be: 0,
};
let request = GlyphRequest::new(&shape, &placement, &frame, &effects);
let mut run = Run::default();
let glyph = run.render(&mut raster, &request, &mut work)?.ok_or("nothing drawn")?;

// The run's fill, border and shadow.
let composite = Composite::new(&mut raster, &effects, &frame, [&glyph], &mut work)?;
assert_eq!(composite.origin, glyph.origin());
assert!(composite.fill.is_some() && composite.border.is_some() && composite.shadow.is_some());
# Ok::<(), Box<dyn std::error::Error>>(())
```

A bitmap's `position` is its first pixel relative to the origin it is placed
against: a glyph's fill and border each count from their `PlacedBitmap::origin`,
and a run's composite from `Composite::origin`, the least origin of its glyphs.

`Run::render` draws one glyph of a run in one call. A renderer that keeps the
bitmaps it draws, as libass's caches do, renders through `Run::render_with` and
a `GlyphSource` of its own. The run places the glyph and asks the source for
its fill under a `Quantized` transform, its opaque box (`Shape::unit_box` under
the box's transform) and its border, a `PlacedStroke`: how the outline is
stroked (`BorderStroke::stroke`, which returns the border in storage of exactly
its size) and where the stroked outline is placed (`PlacedStroke::place`). The
source hands out what it keeps and draws the rest (`Raster::draw`), held
through a handle of its own (`GlyphSource::Bitmap`; `Run::render` uses
`Arc<Bitmap>`), which the run and `Composite::new` hold them by. A source bitmap
with no pixels is omitted from the run. A bitmap is
then keyed by its shape and its `BitmapTransform`, a stroked border by its
glyph and its `BorderStroke`, and a composite by `Effects::key` and its glyphs'
bitmaps and places in the run, whose origin `Composite::origin_of` gives before
the composite exists, as libass keys them. Use `triergon_core::ordered_max`
when applying the same style policy to a pair of floating-point values.

`Raster::blur` returns `Error::Overflow` when its scratch size cannot be
represented on the target.

## Supported

| Stage | What libass does | Here |
|---|---|---|
| Outlines | conversion from font outlines, rectangles, rotation by 90°, affine and perspective transforms, the least x a `\kf` run is timed from, control boxes | `Outline`, `Matrix`, `Projection` |
| Borders | offset outlines of `\bord`, `\xbord` and `\ybord`, at the scale a glyph's border is stroked at | `Raster::stroke`, `Pen`, `BorderStroke` |
| Rasteriser | the tile rasteriser with 16×16 tiles (the default build, without large tiles) | `Raster::rasterize`, `Shape` |
| Glyph bitmaps | the 3D transform of `\frx` `\fry` `\frz` `\fax` `\fay`, its quantisation and restoration, each glyph's fill and border and the opaque box of `\bord` style 3 | `Run::render`, `GlyphRequest`, `Placement`, `FrameScale`, `Run`, `PlacedStroke`, `GlyphBitmaps`; `Quantized::standalone` and `Raster::draw` for the drawing of a vector clip |
| Blur | the cascade Gaussian of `\blur` and its coefficients, the `\be` box blur | `Raster::blur` |
| Composition | how a run's fill, border and shadow combine, the quantised blur and shadow offset, the border's subtraction of the fill, the sub-pixel shadow shift, the additive blend | `Composite::new`, `Effects`, `Border`, `Shadow`, `Composite`, `Bitmap` |
| Clipping | `\clip` and `\iclip` rectangles and the `\kf` split; the multiply blends of vector clips | `Clip`, `ClipFrame`, `Bitmap::multiply`, `Bitmap::multiply_inverse` |

`Raster::stroke` writes the outer (+offset) and inner (−offset) outline of a
border in one pass over the source's contours, with libass's joins, round caps,
spline fitting and error bounds, and matches libass point for point and segment
for segment.

`round_ties_even_i32` rounds a coordinate to the nearest saturating
signed integer, with ties to even and NaN to zero.

The arithmetic is libass's own: 26.6 integer subdivision with its rounding, the
16-bit wrapping of the tile and blur engines, `lrint` rounding to even, and the
treatment of NaN by C's `a > b ? a : b`. Floating-point expressions keep the C source's
order and grouping without fused multiply-adds, so the correctly rounded
operations give the same result on every target. Two further properties:

- **libass's C engine.** Bitmaps match libass's plain C bitmap engine
  (`ass_bitmap_engine_init(ASS_CPU_FLAG_NONE)`: 16×16 tiles and rows aligned to
  16 bytes), which is what libass runs on 32-bit ARMv7. Bitmaps keep its stride
  (the width rounded up to 16), every pass works over the width and the row
  padding stays zero. libass's SIMD engines depart from it, for example by
  blurring `\be` over whole rows into the padding.
- **libm.** Five functions come from the platform's libm, as libass's do: the
  sine and cosine of the `\frx`, `\fry` and `\frz` rotations
  (`Placement::rotation`), `log1p` and `expm1`, which quantise the `\blur`
  radius and restore its variance (`Effects::blur`), and `exp` in the Gaussian
  blur's coefficients (`Raster::blur` and `Composite::new`). Libms do not
  guarantee correct rounding for these, so results that depend on them match
  libass built against the same libm and can differ between platforms.

## Behaviour and limits

Every input-dependent allocation is charged to the `Budget` a value was created
with: outlines, bitmaps and the rasteriser's, stroker's and blur's scratch, which
a `Raster` keeps and reuses. Work is charged to the `WorkBudget` the caller
passes to each stage, one per frame: subdivision steps, emitted points, polyline
segments and 16×16 tiles filled, and every 16 pixels of a row a blur stage
writes or a run's glyph bitmaps are summed into, charged before the stage
allocates or runs. `Limits` bounds the points of a stroked outline
(`outline_points`, default 2²²) and the bytes of a bitmap (`bitmap_bytes`,
default `MAX_BITMAP_BYTES`, libass's own bound just under 2³¹ bytes, so only the
budget limits what libass draws). Running out of work or exceeding a limit is
`Error::Policy`. A bitmap beyond libass's bound is not drawn, and a blur whose
intermediate planes would pass it leaves the bitmap unblurred, as in libass.
Shifting a bitmap without coverage updates only its origin. A refused stroke
clears its destination shape. Rasterising a valid bitmap reports the budget's
allocation errors when the pool runs out.

Outline coordinates stay within ±(2²⁸ − 1); conversions, transforms and border
joins that leave the range are `Error::Invalid`, and the glyph pipeline drops such outlines as
libass does. Where libass's result depends on the target for values far out of
range (conversions of doubles beyond the `long` range, shifts by 32 or more), the
crate follows libass on 32-bit ARM hard-float with GCC on every target:
conversions saturate, NaN converts to 0 and such shifts give 0. No input panics,
including arithmetic overflow in debug builds.

## Not supported

- Glyph loading, hinting, synthetic styles and decoration lines
  (`triergon-font` and the renderer).
- Drawing parsing and the image list, including where vector clips overlap and
  how their images are allocated (the renderer).
- The large-tile build of libass (`--enable-large-tiles`) and its SIMD engines.

## Conformance

The comparison with libass 0.17.5's C engine runs through
[raster-worker](../raster-worker/README.md) and the `harness/features/raster-*`
features (`cargo xtask raster compare`). The on-demand
[raster sweep](../../harness/features/raster-sweep/contract.json) records a composite
whose allocation fails as `Error::Allocation` where the 32-bit ARMv7 reference omits it.
Results are in [docs/status.md](../../docs/status.md).

## Licence

MIT or Apache-2.0, at your option, with libass 0.17.5's ISC licence: the outline,
stroking, rasterising, blur, composition and clipping stages are translated from
libass. `LICENSE` holds the notice, and
[docs/provenance.md](../../docs/provenance.md#triergon-raster) lists the modules.
