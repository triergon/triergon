//! Renderer settings as libass's setters choose them, in the form
//! [`Settings`](crate::Settings) holds: the cache limits
//! `ass_set_cache_limits` sets ([`cache_limits`]), and what cached bitmaps count
//! towards them.
//!
//! Reference: libass 0.17.5.
//! Translated from libass 0.17.5 (see `docs/provenance.md`).

use crate::CacheLimits;

/// The share of the megabytes that composites get: one part in
/// `COMPOSITE_RATIO + 1`.
const COMPOSITE_RATIO: usize = 2;

/// The limits `ass_set_cache_limits(glyphs, megabytes)` sets: `glyphs`
/// outlines, and `megabytes` MiB split two thirds to glyph bitmaps and one
/// third to composites. libass reads 0 as its default for either value; here
/// 0 keeps nothing beyond what the last frame holds. Font descriptions keep
/// their bound, [`CacheLimits::FONTS`].
pub const fn cache_limits(glyphs: usize, megabytes: usize) -> CacheLimits {
    let total = megabytes.saturating_mul(1 << 20);
    let composite_bytes = total / (COMPOSITE_RATIO + 1);
    CacheLimits {
        outlines: glyphs,
        bitmap_bytes: total - composite_bytes,
        composite_bytes,
        fonts: CacheLimits::FONTS,
    }
}

/// What bitmaps and composites count towards the byte limits: their pixels and
/// the sizes of libass's records for them on the target.
pub(crate) const COUNTS: Counts = Counts::new(size_of::<usize>());

pub(crate) struct Counts {
    /// A bitmap without pixels, its key and the outline it is drawn from.
    bitmap: usize,
    /// A composite without glyphs or pixels, and its key.
    composite: usize,
    /// A glyph of a composite's key.
    glyph: usize,
}

impl Counts {
    const fn new(word: usize) -> Self {
        let entry = 8 * word;
        let bitmap = 16 + 2 * word;
        let bitmap_key = word + 32;
        let outline = (13 * word + 28).next_multiple_of(word);
        let composite_key = 24 + 2 * word;
        Self {
            bitmap: entry + bitmap_key + bitmap + outline,
            composite: entry + composite_key + 3 * bitmap,
            glyph: 2 * word + 16,
        }
    }

    pub(crate) const fn bitmap(&self, pixels: usize, points: usize, segments: usize) -> usize {
        self.bitmap
            .saturating_add(pixels)
            .saturating_add(points.saturating_mul(8))
            .saturating_add(segments)
    }

    pub(crate) const fn composite(&self, glyphs: usize, pixels: usize) -> usize {
        self.composite
            .saturating_add(glyphs.saturating_mul(self.glyph))
            .saturating_add(pixels)
    }
}

#[cfg(test)]
mod tests {
    use super::{COUNTS, Counts, cache_limits};
    use crate::CacheLimits;

    #[test]
    fn cache_limits_split_as_libass_splits_them() {
        let default = CacheLimits::default();
        assert_eq!(
            (
                default.outlines,
                default.bitmap_bytes,
                default.composite_bytes
            ),
            (10_000, 128 << 20, 64 << 20)
        );
        let player = cache_limits(1000, 24);
        assert_eq!(
            (player.outlines, player.bitmap_bytes, player.composite_bytes),
            (1000, 16 << 20, 8 << 20)
        );
    }

    #[test]
    fn entry_counts_hold_for_both_word_sizes() {
        // The record, key, bitmap and outline of a bitmap; the record, key and
        // bitmaps of a composite; a composite's glyph.
        for (word, bitmap, composite, glyph) in [
            (8, 64 + 40 + 32 + 136, 64 + 40 + 96, 32),
            (4, 32 + 36 + 24 + 80, 32 + 32 + 72, 24),
        ] {
            let counts = Counts::new(word);
            assert_eq!(counts.bitmap(100, 3, 2), bitmap + 100 + 24 + 2);
            assert_eq!(counts.composite(2, 100), composite + 2 * glyph + 100);
        }
    }

    #[test]
    fn counts_saturate() {
        assert_eq!(COUNTS.bitmap(usize::MAX, usize::MAX, 1), usize::MAX);
        assert_eq!(COUNTS.composite(usize::MAX, 1), usize::MAX);
    }
}
