//! The images a frame is drawn from (libass's `ASS_Image` list): each
//! run's shadow, border and fill clipped by the event's clip rectangle and
//! split for `\kf` karaoke, multiplied by a vector clip, and the opaque
//! background of `BorderStyle` 4.
//! Translated from libass 0.17.5 (see `docs/provenance.md`).

use std::sync::Arc;

use triergon_core::{Budget, BudgetVec, Error, Result};
use triergon_raster::compat::libass::{Clip, ClipFrame, Colour, PlacedBitmap};
use triergon_raster::{Bitmap, Limits, Rect};

use super::bitmaps::{Combined, Composited, SharedBitmap};
use super::cache::Kept;
use crate::{Karaoke, Rgba};

/// What an image draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageKind {
    /// Glyph fills (libass's `IMAGE_TYPE_CHARACTER`).
    Fill,
    /// Borders (`IMAGE_TYPE_OUTLINE`).
    Border,
    /// Shadows (`IMAGE_TYPE_SHADOW`).
    Shadow,
    /// The opaque box of `BorderStyle` 4 behind an event, for which libass
    /// leaves the type uninitialised.
    Background,
}

/// How a frame differs from the one rendered before it, as
/// `ass_render_frame` reports it: a player may keep showing the previous
/// images when nothing changed, or move them when only positions did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Change {
    /// The same images, pixels and places (libass's 0).
    None,
    /// The same images and pixels, some in other places (1).
    Positions,
    /// Other images or pixels (2): a different count, size, colour or bitmap.
    Content,
}

impl Change {
    /// Image by image, the greatest difference; a list longer or shorter
    /// than the previous one is new content.
    pub(super) fn between(previous: &[Image], current: &[Image]) -> Self {
        if previous.len() != current.len() {
            return Self::Content;
        }
        previous
            .iter()
            .zip(current)
            .map(|(a, b)| a.compare(b))
            .max()
            .unwrap_or(Self::None)
    }
}

/// The part of a composited run an image shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Fill,
    Border,
    Shadow,
}

/// Where an image's pixels come from: a part of a composited run, which
/// the composite cache gives for an equal key as long as anything holds
/// it, or pixels made for this image alone, which [`apply_vector_clip`]
/// makes for every clipped image.
#[derive(Clone, Debug)]
enum Source {
    Run(Kept<Composited>, Part),
    Own(Arc<Bitmap>),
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
    /// Other content when the size, stride, colour or bitmap differ, else
    /// other positions when the place differs. libass compares the bitmap's
    /// address: the same pixels of the same cached composite.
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

    /// The bitmap the image shows a window of.
    fn pixels(&self) -> Option<&Bitmap> {
        match &self.source {
            Source::Run(composite, part) => match part {
                Part::Fill => composite.fill.as_ref(),
                Part::Border => composite.border.as_ref(),
                Part::Shadow => composite.shadow.as_ref(),
            },
            Source::Own(bitmap) => Some(bitmap),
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
        let (stride, data) = self
            .pixels()
            .map_or((0, &[][..]), |b| (b.stride(), b.data()));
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

#[cfg(test)]
mod tests {
    use super::*;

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

/// How an event's images are clipped.
#[derive(Clone, Copy, Debug)]
pub(super) struct Clipping {
    pub clip: Clip,
    pub frame: ClipFrame,
}

/// A vector clip drawn in the frame: its drawing's fill, held in the bitmap
/// cache while it clips.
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
    out: &mut BudgetVec<Image>,
) -> Result<()> {
    let start = out.len();
    let mut emit = |run: &Combined,
                    which: Part,
                    bitmap: &Bitmap,
                    colours: [Rgba; 2],
                    split: i32,
                    kind: ImageKind|
     -> Result<()> {
        for part in clipping
            .clip
            .parts(bitmap, run.origin, split, &clipping.frame)
        {
            out.try_push(Image {
                kind,
                x: part.position.x,
                y: part.position.y,
                colour: match part.colour {
                    Colour::First => colours[0],
                    Colour::Second => colours[1],
                },
                width: part.width,
                height: part.height,
                column: part.source_x,
                row: part.source_y,
                stride: bitmap.stride(),
                source: Source::Run(run.composite.clone(), which),
            })
            .map_err(|e| e.error)?;
        }
        Ok(())
    };
    const WHOLE: i32 = 1_000_000;
    if with_shadows {
        for run in runs {
            if let Some(shadow) = &run.composite.shadow {
                emit(
                    run,
                    Part::Shadow,
                    shadow,
                    [run.colours[3], Rgba(0)],
                    WHOLE,
                    ImageKind::Shadow,
                )?;
            }
        }
    }
    for run in runs {
        if let Some(border) = &run.composite.border
            && !(run.effect == Some(Karaoke::Outline) && run.effect_timing <= 0)
        {
            emit(
                run,
                Part::Border,
                border,
                [run.colours[2], Rgba(0)],
                WHOLE,
                ImageKind::Border,
            )?;
        }
    }
    for run in runs {
        let Some(fill) = &run.composite.fill else {
            continue;
        };
        let (colours, split) = match run.effect {
            Some(Karaoke::Switch | Karaoke::Outline) => {
                let colour = if run.effect_timing > 0 {
                    run.colours[0]
                } else {
                    run.colours[1]
                };
                ([colour, Rgba(0)], WHOLE)
            }
            Some(Karaoke::Fill) => ([run.colours[0], run.colours[1]], run.effect_timing),
            None => ([run.colours[0], Rgba(0)], WHOLE),
        };
        emit(run, Part::Fill, fill, colours, split, ImageKind::Fill)?;
    }
    if let Some(mask) = mask {
        for image in &mut out.as_mut_slice()[start..] {
            apply_vector_clip(image, mask, budget)?;
        }
    }
    Ok(())
}

/// Multiplies `image` by the vector clip (or its inverse) where they
/// overlap, into new pixels; a regular clip leaves an empty image where they
/// do not.
fn apply_vector_clip(image: &mut Image, mask: &ClipMask, budget: &Budget) -> Result<()> {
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
    if mask.inverse {
        if disjoint {
            return Ok(());
        }
        let mut pixels = copy(image, 0, 0, image.width, image.height, budget)?;
        pixels.multiply_inverse(clip, bx - ax, by - ay);
        image.source = Source::Own(Arc::new(pixels));
        (image.column, image.row) = (0, 0);
    } else {
        if disjoint {
            image.width = 0;
            image.height = 0;
            image.stride = 0;
            return Ok(());
        }
        let (aleft, atop) = ((left - ax) as usize, (top - ay) as usize);
        let mut pixels = copy(image, aleft, atop, w as usize, h as usize, budget)?;
        pixels.multiply(clip, bx - left, by - top);
        let stride = pixels.stride();
        image.source = Source::Own(Arc::new(pixels));
        (image.column, image.row) = (0, 0);
        image.x = left;
        image.y = top;
        image.width = w as usize;
        image.height = h as usize;
        image.stride = stride;
    }
    Ok(())
}

/// The `width` × `height` pixels of `image` from (`x`, `y`) as a bitmap of
/// their own.
fn copy(
    image: &Image,
    x: usize,
    y: usize,
    width: usize,
    height: usize,
    budget: &Budget,
) -> Result<Bitmap> {
    let mut bitmap = Bitmap::new(budget, width, height, &Limits::default())?;
    for (dst, src) in bitmap.rows_mut().zip(image.rows().skip(y)) {
        dst[..width].copy_from_slice(&src[x..x + width]);
    }
    Ok(bitmap)
}

/// The box of a `BorderStyle` 4 event, its positive shadow added around it,
/// in the back colour.
pub(super) fn background(
    area: Rect,
    frame: (i32, i32),
    colour: Rgba,
    budget: &Budget,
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
    let mut bitmap = Bitmap::new(budget, w as usize, h as usize, &Limits::default())?;
    for row in bitmap.rows_mut() {
        row.fill(0xff);
    }
    Ok(Some(Image {
        kind: ImageKind::Background,
        x: left,
        y: top,
        colour,
        width: w as usize,
        height: h as usize,
        stride: bitmap.stride(),
        column: 0,
        row: 0,
        source: Source::Own(Arc::new(bitmap)),
    }))
}

/// Drops the fully transparent images, as libass does when it joins the
/// events' lists.
pub(super) fn drop_transparent(images: &mut BudgetVec<Image>) {
    let mut kept = 0;
    let slice = images.as_mut_slice();
    for i in 0..slice.len() {
        if !slice[i].is_transparent() {
            slice.swap(kept, i);
            kept += 1;
        }
    }
    while images.len() > kept {
        images.pop();
    }
}
