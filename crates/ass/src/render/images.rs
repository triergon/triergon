//! Draws backgrounds and clipped run images, including karaoke splits.
//! Translated from libass 0.17.5 (see `docs/provenance.md`).

use std::sync::Arc;

use triergon_core::{Budget, BudgetVec, Error, Result, WorkBudget};
use triergon_raster::compat::libass::{Clip, ClipFrame, Colour, PlacedBitmap};
use triergon_raster::{Bitmap, Limits, Rect};

use super::bitmaps::{Combined, Composited, SharedBitmap};
use super::kept::Kept;
use crate::{Karaoke, Rgba, charge};

/// What an image draws, by libass's number for its type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageKind {
    /// Glyph fills (libass's `IMAGE_TYPE_CHARACTER`).
    Fill = 0,
    /// Borders (`IMAGE_TYPE_OUTLINE`).
    Border = 1,
    /// Shadows (`IMAGE_TYPE_SHADOW`).
    Shadow = 2,
    /// The opaque box of `BorderStyle` 4 behind an event. libass has no number
    /// for it: it leaves the type uninitialised.
    Background = 3,
}

/// How a frame differs from the one rendered before it, as
/// `ass_render_frame` numbers it: a player may keep showing the previous
/// images when nothing changed, or move them when only positions did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Change {
    /// The same images, pixels and places.
    None = 0,
    /// The same images and pixels, some in other places.
    Positions = 1,
    /// Other images or pixels: a different count, size, colour or bitmap.
    Content = 2,
}

impl Change {
    /// A changed image count is content change.
    pub(super) fn between(previous: &[Image], current: &[Image]) -> Self {
        if previous.len() != current.len() {
            return Self::Content;
        }
        let mut change = Self::None;
        for (a, b) in previous.iter().zip(current) {
            change = change.max(a.compare(b));
            if change == Self::Content {
                break;
            }
        }
        change
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Fill = 0,
    Border = 1,
    Shadow = 2,
}

impl Part {
    fn bitmap(self, composite: &Composited) -> Option<&Bitmap> {
        composite[self as usize].as_ref()
    }
}

/// Unclipped images share the composite. Vector-clipped images own their pixels.
#[derive(Clone, Debug)]
enum Source {
    Run(Kept<Composited>, Part),
    Own(Arc<Bitmap>),
    /// The one row that every row of a box repeats.
    Box(Arc<Bitmap>),
}

/// One image of a frame: an alpha bitmap to blend in one colour at a frame
/// position. Its pixels may be shared with other images and with the
/// renderer's caches.
#[derive(Clone, Debug)]
pub struct Image {
    /// What the image draws.
    pub kind: ImageKind,
    /// The frame column of its left edge; it may lie outside the frame.
    pub x: i32,
    /// The frame row of its top edge.
    pub y: i32,
    /// The colour, alpha inverted as in ASS: 0 is opaque.
    pub colour: Rgba,
    width: usize,
    height: usize,
    column: usize,
    row: usize,
    /// libass's row stride, 0 for an image a vector clip emptied.
    stride: usize,
    source: Source,
}

impl Image {
    /// Shared bitmap identity preserves content across position changes.
    fn compare(&self, other: &Self) -> Change {
        let same_pixels = match (&self.source, &other.source) {
            (Source::Run(a, p), Source::Run(b, q)) => {
                Kept::ptr_eq(a, b) && p == q && self.column == other.column && self.row == other.row
            }
            _ => false,
        };
        if self.width != other.width
            || self.height != other.height
            || self.stride != other.stride
            || self.colour != other.colour
            || !same_pixels
        {
            Change::Content
        } else if self.x != other.x || self.y != other.y {
            Change::Positions
        } else {
            Change::None
        }
    }

    /// The width in pixels.
    pub const fn width(&self) -> usize {
        self.width
    }

    /// The height in pixels.
    pub const fn height(&self) -> usize {
        self.height
    }

    /// The alpha rows, top to bottom, each [`Image::width`] bytes: 255 is
    /// fully covered.
    pub fn rows(&self) -> impl ExactSizeIterator<Item = &[u8]> + '_ {
        let (stride, data) = match &self.source {
            Source::Run(composite, part) => part
                .bitmap(composite)
                .map_or((0, &[][..]), |b| (b.stride(), b.data())),
            Source::Own(bitmap) => (bitmap.stride(), bitmap.data()),
            Source::Box(row) => (0, row.data()),
        };
        (0..self.height).map(move |y| {
            let start = (self.row + y) * stride + self.column;
            &data[start..start + self.width]
        })
    }

    /// Composites this image over a straight-alpha RGBA frame, clipped to its
    /// `width` and `height` in pixels. `stride` is the distance in bytes between
    /// row starts. Pixels outside the image and row padding keep their values.
    /// Each resulting component is rounded to the nearest byte.
    ///
    /// Returns [`Error::Invalid`] for a short stride, [`Error::Truncated`] for
    /// a short frame, or [`Error::Overflow`] if its extent overflows `usize`.
    /// Validation precedes any pixel writes.
    pub fn blend_rgba(
        &self,
        frame: &mut [u8],
        width: usize,
        height: usize,
        stride: usize,
    ) -> Result<()> {
        if width == 0 || height == 0 {
            return Ok(());
        }
        let row_bytes = width.checked_mul(4).ok_or(Error::Overflow)?;
        if stride < row_bytes {
            return Err(Error::Invalid("RGBA frame stride"));
        }
        let extent = (height - 1)
            .checked_mul(stride)
            .and_then(|at| at.checked_add(row_bytes))
            .ok_or(Error::Overflow)?;
        let frame = frame.get_mut(..extent).ok_or(Error::Truncated)?;
        let (left, skip_x, columns) = overlap(self.x, self.width, width);
        let (top, skip_y, rows) = overlap(self.y, self.height, height);
        let opacity = u32::from(self.colour.opacity());
        if columns == 0 || opacity == 0 {
            return Ok(());
        }
        let colour = [self.colour.r(), self.colour.g(), self.colour.b()];
        for (y, coverages) in self.rows().skip(skip_y).take(rows).enumerate() {
            let start = (top + y) * stride + left * 4;
            let pixels = frame[start..start + columns * 4].chunks_exact_mut(4);
            for (pixel, &coverage) in pixels.zip(&coverages[skip_x..skip_x + columns]) {
                let alpha = u32::from(coverage) * opacity;
                if alpha == 0 {
                    continue;
                }
                const FULL: u32 = 255 * 255;
                let source = alpha * 255;
                let destination = (FULL - alpha) * u32::from(pixel[3]);
                let combined = source + destination;
                for (channel, component) in pixel[..3].iter_mut().zip(colour) {
                    let value = u32::from(component) * source + u32::from(*channel) * destination;
                    *channel = ((value + combined / 2) / combined) as u8;
                }
                pixel[3] = ((combined + FULL / 2) / FULL) as u8;
            }
        }
        Ok(())
    }

    /// Moves the image down by `shift` rows, cutting it to `frame_height`.
    pub(super) fn shift(&mut self, shift: i32, frame_height: i32) {
        let mut y = self.y.wrapping_add(shift);
        let mut h = self.height as i32;
        if y < 0 {
            h += y;
            self.row = self.row.wrapping_add(y.unsigned_abs() as usize);
            y = 0;
        }
        if y.wrapping_add(h) >= frame_height {
            h -= y.wrapping_add(h) - frame_height;
        }
        if h <= 0 {
            h = 0;
            y = 0;
        }
        self.y = y;
        self.height = h as usize;
    }

    fn is_transparent(&self) -> bool {
        self.colour.0 & 0xff == 0xff
    }
}

fn overlap(origin: i32, length: usize, frame_length: usize) -> (usize, usize, usize) {
    let start = origin.max(0) as usize;
    let skipped = origin.min(0).unsigned_abs() as usize;
    let count = length
        .saturating_sub(skipped)
        .min(frame_length.saturating_sub(start));
    (start, skipped, count)
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Clipping {
    pub clip: Clip,
    pub frame: ClipFrame,
}

/// A vector clip keeps its cached fill alive.
#[derive(Debug)]
pub(super) struct ClipMask {
    pub bitmap: PlacedBitmap<SharedBitmap>,
    pub inverse: bool,
}

/// An event's images: the shadows, then the borders, then the fills of every
/// run (a `\ko` border waits for its syllable), clipped, then the vector clip.
pub(super) fn text_images(
    runs: &[Combined],
    clipping: &Clipping,
    with_shadows: bool,
    mask: Option<&ClipMask>,
    budget: &Budget,
    work: &mut WorkBudget,
    out: &mut BudgetVec<Image>,
) -> Result<()> {
    let start = out.len();
    // No frame reaches this column, so an image split there is all one colour.
    const WHOLE: i32 = i32::MAX;
    for which in [Part::Shadow, Part::Border, Part::Fill] {
        if which == Part::Shadow && !with_shadows {
            continue;
        }
        for run in runs {
            let Some(bitmap) = which.bitmap(&run.composite) else {
                continue;
            };
            let (kind, first, second, split) = match which {
                Part::Shadow => (ImageKind::Shadow, run.colours.back, Rgba(0), WHOLE),
                Part::Border => {
                    if run.effect == Some(Karaoke::Outline) && run.effect_timing <= 0 {
                        continue;
                    }
                    (ImageKind::Border, run.colours.outline, Rgba(0), WHOLE)
                }
                Part::Fill => match run.effect {
                    Some(Karaoke::Fill) => (
                        ImageKind::Fill,
                        run.colours.primary,
                        run.colours.secondary,
                        run.effect_timing,
                    ),
                    Some(Karaoke::Switch | Karaoke::Outline) if run.effect_timing <= 0 => {
                        (ImageKind::Fill, run.colours.secondary, Rgba(0), WHOLE)
                    }
                    _ => (ImageKind::Fill, run.colours.primary, Rgba(0), WHOLE),
                },
            };
            for part in clipping
                .clip
                .parts(bitmap, run.origin, split, &clipping.frame)
            {
                out.try_push(Image {
                    kind,
                    x: part.position.x,
                    y: part.position.y,
                    colour: match part.colour {
                        Colour::First => first,
                        Colour::Second => second,
                    },
                    width: part.width,
                    height: part.height,
                    column: part.source_x,
                    row: part.source_y,
                    stride: bitmap.stride(),
                    source: Source::Run(run.composite.clone(), which),
                })?;
            }
        }
    }
    if let Some(mask) = mask {
        for image in &mut out.as_mut_slice()[start..] {
            apply_vector_clip(image, mask, budget, work)?;
        }
    }
    Ok(())
}

/// Multiplies `image` by the vector clip (or its inverse) where they
/// overlap, into new pixels; a regular clip leaves an empty image where they
/// do not. The new pixels are charged a unit for each 16 of a row, as the
/// rasterizer charges the bitmaps it composites.
fn apply_vector_clip(
    image: &mut Image,
    mask: &ClipMask,
    budget: &Budget,
    work: &mut WorkBudget,
) -> Result<()> {
    // The sums below cannot overflow: images end within the frame or its content
    // area, whose sides are `i32`, and the rasterizer places and sizes a clip
    // within its outline bounds.
    let (ax, ay) = (image.x, image.y);
    let (aw, ah) = (image.width as i32, image.height as i32);
    let clip = &*mask.bitmap.bitmap;
    let origin = mask.bitmap.origin;
    let bx = origin.x.wrapping_add(clip.position.x);
    let by = origin.y.wrapping_add(clip.position.y);
    let (bw, bh) = (clip.width() as i32, clip.height() as i32);
    let left = ax.max(bx);
    let top = ay.max(by);
    let right = (ax + aw).min(bx + bw);
    let bottom = (ay + ah).min(by + bh);
    let (w, h) = (right - left, bottom - top);
    let disjoint = ax + aw < bx || ay + ah < by || ax > bx + bw || ay > by + bh || h == 0 || w == 0;
    if disjoint {
        if !mask.inverse {
            (image.width, image.height, image.stride) = (0, 0, 0);
        }
        return Ok(());
    }
    let (x, y, width, height) = if mask.inverse {
        (ax, ay, image.width, image.height)
    } else {
        (left, top, w as usize, h as usize)
    };
    let (column, row) = ((x - ax) as usize, (y - ay) as usize);
    charge(work, width.div_ceil(16).saturating_mul(height))?;
    let mut pixels = Bitmap::new(budget, width, height, &Limits::default())?;
    for (dst, src) in pixels.rows_mut().zip(image.rows().skip(row)) {
        dst[..width].copy_from_slice(&src[column..column + width]);
    }
    if mask.inverse {
        pixels.multiply_inverse(clip, bx - x, by - y);
    } else {
        pixels.multiply(clip, bx - x, by - y);
        (image.x, image.y, image.width, image.height) = (x, y, width, height);
        image.stride = pixels.stride();
    }
    image.source = Source::Own(Arc::new(pixels));
    (image.column, image.row) = (0, 0);
    Ok(())
}

/// The box of a `BorderStyle` 4 event, its positive shadow added around it,
/// in the back colour. It stores one row, whatever its height.
pub(super) fn background(
    area: Rect,
    frame: (i32, i32),
    colour: Rgba,
    budget: &Budget,
    work: &mut WorkBudget,
) -> Result<Option<Image>> {
    let clamp = |v: i32, max: i32| v.clamp(0, max);
    let left = clamp(area.x_min, frame.0);
    let top = clamp(area.y_min, frame.1);
    let right = clamp(area.x_max, frame.0);
    let bottom = clamp(area.y_max, frame.1);
    let (w, h) = (right - left, bottom - top);
    if w < 1 || h < 1 {
        return Ok(None);
    }
    charge(work, (w as usize).div_ceil(16))?;
    let mut row = Bitmap::new(budget, w as usize, 1, &Limits::default())?;
    for pixels in row.rows_mut() {
        pixels.fill(0xff);
    }
    Ok(Some(Image {
        kind: ImageKind::Background,
        x: left,
        y: top,
        colour,
        width: w as usize,
        height: h as usize,
        stride: row.stride(),
        column: 0,
        row: 0,
        source: Source::Box(Arc::new(row)),
    }))
}

pub(super) fn drop_transparent(images: &mut BudgetVec<Image>) {
    let mut kept = 0;
    let slice = images.as_mut_slice();
    for i in 0..slice.len() {
        if !slice[i].is_transparent() {
            slice.swap(kept, i);
            kept += 1;
        }
    }
    images.truncate(kept);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_box_stores_one_row_and_shows_them_all() -> Result<()> {
        let budget = Budget::new(1 << 16)?;
        let before = budget.used();
        let area = Rect::new(-10, 100, 3850, 2000);
        let work = &mut WorkBudget::new(240);
        let Some(mut image) = background(area, (3840, 2160), Rgba(0), &budget, work)? else {
            panic!("a box inside the frame");
        };
        assert_eq!(budget.used() - before, 3840);
        assert_eq!((image.x, image.y), (0, 100));
        // Moved above the frame, its first rows are cut.
        for (shift, height) in [(0, 1900), (-150, 1850)] {
            image.shift(shift, 2160);
            assert_eq!((image.width(), image.height()), (3840, height));
            assert_eq!(image.rows().len(), height);
            assert!(image.rows().all(|row| row == [255; 3840]));
        }
        Ok(())
    }

    #[test]
    fn straight_alpha_blend_clips_and_preserves_padding() -> Result<()> {
        let budget = Budget::new(4096)?;
        let mut bitmap = Bitmap::new(&budget, 3, 2, &Limits::default())?;
        for (row, coverage) in bitmap.rows_mut().zip([[255; 3], [0, 128, 255]]) {
            row.copy_from_slice(&coverage);
        }
        let image = Image {
            kind: ImageKind::Fill,
            x: -1,
            y: -1,
            colour: Rgba(0xff00_007f),
            width: 3,
            height: 2,
            column: 0,
            row: 0,
            stride: bitmap.stride(),
            source: Source::Own(Arc::new(bitmap)),
        };
        let mut frame = [0, 0, 255, 128, 10, 20, 30, 0, 11, 22, 33, 44];
        assert_eq!(
            image.blend_rgba(&mut frame[..7], 2, 1, 12),
            Err(Error::Truncated)
        );
        assert_eq!(frame, [0, 0, 255, 128, 10, 20, 30, 0, 11, 22, 33, 44]);
        image.blend_rgba(&mut frame, 2, 1, 12)?;
        assert_eq!(frame, [102, 0, 153, 160, 255, 0, 0, 128, 11, 22, 33, 44]);
        Ok(())
    }
}
