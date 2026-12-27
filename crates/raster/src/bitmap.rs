//! Alpha bitmaps and the blends libass combines them with.
//! Translated from libass 0.17.5 (see `docs/provenance.md`).

use triergon_core::{Budget, BudgetVec, Error, Result};

use crate::geometry::Vector;
use crate::limits::{Limits, MAX_BITMAP_BYTES};

/// Row alignment: strides are multiples of 16 bytes, as libass's C engine (and
/// its NEON and SSE2 engines) lay bitmaps out.
pub(crate) const ALIGNMENT: usize = 16;

/// An 8-bit coverage bitmap placed at `position`, which may be changed freely;
/// the size is fixed. Rows are [`Bitmap::stride`] bytes apart. The bytes past
/// the width are zero, and every operation keeps them so, as libass's C engine
/// does.
#[derive(Debug)]
pub struct Bitmap {
    /// The first pixel's column and row, whole pixels, y down, relative to
    /// the origin the bitmap is placed against: the glyph's position, or the
    /// run's for a composite.
    pub position: Vector,
    width: usize,
    height: usize,
    stride: usize,
    data: BudgetVec<u8>,
}

impl Bitmap {
    /// A zeroed `width` × `height` bitmap at the origin.
    ///
    /// # Errors
    ///
    /// `Limit` when the bitmap would exceed [`MAX_BITMAP_BYTES`], libass's
    /// bound; `Policy` when it exceeds `limits.bitmap_bytes`; and the
    /// budget's errors.
    pub fn new(budget: &Budget, width: usize, height: usize, limits: &Limits) -> Result<Self> {
        let stride = Self::stride_within(width, height, limits)?;
        Self::with_stride(budget, width, height, stride)
    }

    fn with_stride(budget: &Budget, width: usize, height: usize, stride: usize) -> Result<Self> {
        let mut data = BudgetVec::new(budget);
        data.try_resize(stride * height, 0)?;
        Ok(Self {
            position: Vector::new(0, 0),
            width,
            height,
            stride,
            data,
        })
    }

    /// The stride of a `width` × `height` bitmap, with the errors of
    /// [`Bitmap::new`]: checked before anything that size is allocated.
    pub(crate) fn stride_within(width: usize, height: usize, limits: &Limits) -> Result<usize> {
        let too_large = Error::Limit {
            requested: width.saturating_mul(height),
            maximum: MAX_BITMAP_BYTES,
        };
        let stride = width.checked_next_multiple_of(ALIGNMENT).ok_or(too_large)?;
        // libass's test, with its rounding: the stride against the bound per row.
        if stride > MAX_BITMAP_BYTES / height.max(1) {
            return Err(too_large);
        }
        if stride * height > limits.bitmap_bytes {
            return Err(Error::Policy("bitmap size"));
        }
        Ok(stride)
    }

    /// [`Bitmap::new`], or `None` for a bitmap beyond libass's bound, which
    /// libass does not draw.
    pub(crate) fn drawable(
        budget: &Budget,
        width: usize,
        height: usize,
        limits: &Limits,
    ) -> Result<Option<Self>> {
        let stride = match Self::stride_within(width, height, limits) {
            Ok(stride) => stride,
            Err(Error::Limit { .. }) => return Ok(None),
            Err(error) => return Err(error),
        };
        Self::with_stride(budget, width, height, stride).map(Some)
    }

    /// The width in pixels.
    pub fn width(&self) -> usize {
        self.width
    }

    /// The nominal height in pixels, including when the width is zero.
    pub fn height(&self) -> usize {
        self.height
    }

    /// Bytes from one row to the next: the width rounded up to 16.
    pub fn stride(&self) -> usize {
        self.stride
    }

    /// All rows, `stride × height` bytes.
    pub fn data(&self) -> &[u8] {
        self.data.as_slice()
    }

    /// Row `y`, `width` bytes; `None` from the height on.
    pub fn row(&self, y: usize) -> Option<&[u8]> {
        // Within the height, `y * stride` is an offset into the data.
        (y < self.height).then(|| &self.data.as_slice()[y * self.stride..][..self.width])
    }

    /// Stored rows in top-to-bottom order, each `width` bytes. A zero-width
    /// bitmap has no stored rows, even when its height is positive.
    pub fn rows(&self) -> impl ExactSizeIterator<Item = &[u8]> + '_ {
        let width = self.width;
        self.data
            .as_slice()
            .chunks_exact(self.stride.max(1))
            .map(move |row| &row[..width])
    }

    /// All rows, mutable, including the zero padding.
    pub(crate) fn data_mut(&mut self) -> &mut [u8] {
        self.data.as_mut_slice()
    }

    /// Mutable stored rows, each `width` bytes. Empty when the width is zero.
    pub fn rows_mut(&mut self) -> impl ExactSizeIterator<Item = &mut [u8]> + '_ {
        let width = self.width;
        self.data
            .as_mut_slice()
            .chunks_exact_mut(self.stride.max(1))
            .map(move |row| &mut row[..width])
    }

    /// A copy charged to `budget`.
    pub fn try_clone(&self, budget: &Budget) -> Result<Self> {
        let mut data = BudgetVec::new(budget);
        data.try_extend_from_slice(self.data())?;
        Ok(Self { data, ..*self })
    }

    /// Adds `src` with its top-left corner at (`x`, `y`) of this bitmap,
    /// saturating at 255. The part outside this bitmap is ignored.
    pub fn add(&mut self, src: &Self, x: i32, y: i32) {
        self.blend::<false>(src, i64::from(x), i64::from(y), |dst, src| {
            for (d, &s) in dst.iter_mut().zip(src) {
                *d = d.saturating_add(s);
            }
        });
    }

    /// Multiplies by the inverse of `src` placed at (`x`, `y`):
    /// `d · (255 − s) + 255 >> 8`, the inverse vector clip.
    pub fn multiply_inverse(&mut self, src: &Self, x: i32, y: i32) {
        self.blend::<false>(src, i64::from(x), i64::from(y), |dst, src| {
            for (d, &s) in dst.iter_mut().zip(src) {
                *d = ((u16::from(*d) * (255 - u16::from(s)) + 255) >> 8) as u8;
            }
        });
    }

    /// Multiplies by `src` placed at (`x`, `y`): `d · s + 255 >> 8`, the vector
    /// clip.
    pub fn multiply(&mut self, src: &Self, x: i32, y: i32) {
        self.blend::<false>(src, i64::from(x), i64::from(y), |dst, src| {
            for (d, &s) in dst.iter_mut().zip(src) {
                *d = ((u16::from(*d) * u16::from(s) + 255) >> 8) as u8;
            }
        });
    }

    /// Runs `op` on each pair of rows where `src`, its top-left corner at
    /// (`x`, `y`), overlaps this bitmap: over their widths, or with `PADDED`
    /// over their whole strides.
    fn blend<const PADDED: bool>(
        &mut self,
        src: &Self,
        x: i64,
        y: i64,
        op: impl Fn(&mut [u8], &[u8]),
    ) {
        let width = |bitmap: &Self| if PADDED { bitmap.stride } else { bitmap.width };
        let Some((dst_x, src_x, width)) = overlap(x, width(src), width(self)) else {
            return;
        };
        let Some((dst_y, src_y, height)) = overlap(y, src.height, self.height) else {
            return;
        };
        let stride = self.stride;
        for row in 0..height {
            let d = &mut self.data.as_mut_slice()[(dst_y + row) * stride + dst_x..][..width];
            let s = &src.data()[(src_y + row) * src.stride + src_x..][..width];
            op(d, s);
        }
    }

    /// Takes the fill out of this border bitmap, as libass does where the fill
    /// shows through: where the border covers more than `fill` it keeps
    /// `border − fill / 2`, elsewhere 0. Only the overlap with `fill`, by their
    /// positions, changes; rows overlap over their whole strides, as libass
    /// computes it.
    pub fn subtract_fill(&mut self, glyph: &Self) {
        let x = i64::from(glyph.position.x) - i64::from(self.position.x);
        let y = i64::from(glyph.position.y) - i64::from(self.position.y);
        self.blend::<true>(glyph, x, y, |border, fill| {
            for (o, &g) in border.iter_mut().zip(fill) {
                *o = if *o > g { *o - g / 2 } else { 0 };
            }
        });
    }

    /// Moves the bitmap by the 26.6 `offset`, as libass moves shadows: its
    /// position by the whole pixels (rounding down), and its coverage right and
    /// down by the remaining 64ths, each pixel passing the fraction
    /// `v · shift >> 6` of itself to its neighbour, from the far edge so moved
    /// coverage is not moved twice.
    pub fn shift_by(&mut self, offset: Vector) {
        self.position.x = self.position.x.wrapping_add(offset.x >> 6);
        self.position.y = self.position.y.wrapping_add(offset.y >> 6);
        let (shift_x, shift_y) = ((offset.x & 63) as u32, (offset.y & 63) as u32);
        if shift_x != 0 {
            for row in self.rows_mut() {
                // Right to left, each pixel gives its share to the one after
                // it; walked without indexing, so no bounds check stays in
                // the loop wherever it is inlined.
                let mut pixels = row.iter_mut().rev();
                let Some(mut right) = pixels.next() else {
                    continue;
                };
                for left in pixels {
                    let moved = ((u32::from(*left) * shift_x) >> 6) as u8;
                    *left -= moved;
                    *right = right.wrapping_add(moved);
                    right = left;
                }
            }
        }
        if shift_y != 0 && self.height > 1 && self.width != 0 {
            let (width, stride) = (self.width, self.stride);
            let data = self.data.as_mut_slice();
            for y in (1..self.height).rev() {
                let (above, below) = data.split_at_mut(y * stride);
                let above = &mut above[(y - 1) * stride..][..width];
                for (a, b) in above.iter_mut().zip(&mut below[..width]) {
                    let moved = ((u32::from(*a) * shift_y) >> 6) as u8;
                    *a -= moved;
                    *b = b.wrapping_add(moved);
                }
            }
        }
    }
}

/// Overlap starts in destination and source, followed by its length.
fn overlap(offset: i64, len: usize, extent: usize) -> Option<(usize, usize, usize)> {
    let start = offset.max(0);
    let end = (offset + len as i64).min(extent as i64);
    (end > start).then(|| {
        (
            start as usize,
            (start - offset) as usize,
            (end - start) as usize,
        )
    })
}

#[cfg(test)]
mod tests {
    use triergon_core::Budget;

    use super::Bitmap;
    use crate::{Limits, Vector};

    fn row(budget: &Budget, values: &[u8]) -> Bitmap {
        let mut bitmap = Bitmap::new(budget, values.len(), 1, &Limits::default()).unwrap();
        bitmap
            .rows_mut()
            .for_each(|row| row.copy_from_slice(values));
        bitmap
    }

    #[test]
    fn blends_combine_the_overlap_only() {
        let budget = Budget::new(1 << 16).unwrap();
        let src = row(&budget, &[100, 128, 128]);
        let mut sum = row(&budget, &[200, 200, 200]);
        sum.add(&src, 1, 0);
        assert_eq!(sum.row(0).unwrap(), [200, 255, 255]);
        let mut product = row(&budget, &[255, 255, 255]);
        product.multiply(&src, 1, 0);
        assert_eq!(product.row(0).unwrap(), [255, 100, 128]);
        let mut inverse = row(&budget, &[255, 255, 255]);
        inverse.multiply_inverse(&src, -1, 0);
        assert_eq!(inverse.row(0).unwrap(), [127, 127, 255]);
        assert_eq!(inverse.data()[3..], [0; 13]);
    }

    #[test]
    fn a_row_past_the_height_is_none() {
        let budget = Budget::new(1 << 16).unwrap();
        let bitmap = row(&budget, &[1, 2, 3]);
        assert_eq!(bitmap.row(0), Some(&[1, 2, 3][..]));
        assert_eq!([bitmap.row(1), bitmap.row(usize::MAX)], [None, None]);
    }

    #[test]
    fn the_fill_is_taken_out_where_the_border_exceeds_it() {
        let budget = Budget::new(1 << 16).unwrap();
        let mut border = row(&budget, &[200, 100, 50]);
        border.subtract_fill(&row(&budget, &[100, 150, 0]));
        assert_eq!(border.row(0).unwrap(), [150, 0, 50]);
    }

    #[test]
    fn a_shift_moves_whole_pixels_and_passes_on_the_fraction() {
        let budget = Budget::new(1 << 16).unwrap();
        let mut bitmap = row(&budget, &[200, 0, 0]);
        bitmap.shift_by(Vector::new(3 * 64 + 32, -64));
        assert_eq!(bitmap.position, Vector::new(3, -1));
        assert_eq!(bitmap.row(0).unwrap(), [100, 100, 0]);
    }
}
