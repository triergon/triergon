//! CLUTs as the reference presents them: the defaults (EN 300 743 clause 10)
//! and the entries of CLUT definitions converted to ARGB words.
use crate::dvb::Depth;
use triergon_pixel::{ChannelRounding, YcbcrMatrix};

/// A CLUT's tables for 2-, 4- and 8-bit regions, as ARGB words
/// (`0xAARRGGBB`).
#[derive(Clone, Debug)]
pub(super) struct Tables {
    two: [u32; 4],
    four: [u32; 16],
    eight: [u32; 256],
}

impl Tables {
    /// Store `word` at entry `id` of one table: the first, in the order 2-,
    /// 4-, 8-bit, whose flag is set in `depths` (bit 2: 2-bit, bit 1: 4-bit,
    /// bit 0: 8-bit) and that has entry `id`. EN 300 743 applies an entry to
    /// every CLUT it flags; the reference applies it to one table only: flags
    /// 3 with id 1 change only the 4-bit table, and with id 20 only the 8-bit
    /// one.
    pub(super) fn set(&mut self, id: u8, depths: u8, word: u32) {
        let id = usize::from(id);
        if depths & 4 != 0 && id < 4 {
            self.two[id] = word;
        } else if depths & 2 != 0 && id < 16 {
            self.four[id] = word;
        } else if depths & 1 != 0 {
            self.eight[id] = word;
        }
    }

    /// The table a region of `depth` uses.
    pub(super) fn get(&self, depth: Depth) -> &[u32] {
        match depth {
            Depth::Two => &self.two,
            Depth::Four => &self.four,
            Depth::Eight => &self.eight,
        }
    }
}

/// The default CLUTs of EN 300 743 clause 10, which a CLUT definition starts
/// from and a region without a defined CLUT uses. The reference writes the
/// clause's intensities as 255 for 100 %, 0xaa for 66.7 %, 0x7f for 50 %, 0x55
/// for 33.3 % and 0x2b for 16.7 %, and its transparencies as alpha 0x3f for
/// 75 % and 0x7f for 50 %. Entry 0 of each table is 0 (transparent black).
pub(super) static DEFAULT: Tables = Tables {
    two: [0, 0xffffffff, 0xff000000, 0xff7f7f7f],
    four: default_four(),
    eight: default_eight(),
};

pub(super) const fn argb(alpha: u32, red: u32, green: u32, blue: u32) -> u32 {
    alpha << 24 | red << 16 | green << 8 | blue
}

/// Entries 1–7 are the full-intensity primaries and their mixes, 8–15 the
/// same at 0x7f; all are opaque.
const fn default_four() -> [u32; 16] {
    let mut table = [0; 16];
    let mut i = 1;
    while i < 16 {
        let level = if i < 8 { 0xff } else { 0x7f };
        table[i] = argb(
            0xff,
            bit(i, 0) * level,
            bit(i, 1) * level,
            bit(i, 2) * level,
        );
        i += 1;
    }
    table
}

/// Bit `n` of `i`, 0 or 1.
const fn bit(i: usize, n: usize) -> u32 {
    ((i >> n) & 1) as u32
}

/// Channel `n` (0 red, 1 green, 2 blue) of 8-bit default entry `i`: `base`,
/// plus `low` for bit `n` and `high` for bit `n + 4`.
const fn channel(i: usize, n: usize, [base, low, high]: [u32; 3]) -> u32 {
    base + bit(i, n) * low + bit(i, n + 4) * high
}

/// Bits 0–2 add red, green and blue at the low step and bits 4–6 at the high
/// step, onto a base; bits 7 and 3 select the group:
///
/// | bit 7 | bit 3 | base | low | high | alpha |
/// |---|---|---|---|---|---|
/// | 0 | 0 | 0 | 0x55 | 0xaa | 0xff (bits 4–6 clear: low 0xff, alpha 0x3f) |
/// | 0 | 1 | 0 | 0x55 | 0xaa | 0x7f |
/// | 1 | 0 | 0x7f | 0x2b | 0x55 | 0xff |
/// | 1 | 1 | 0 | 0x2b | 0x55 | 0xff |
const fn default_eight() -> [u32; 256] {
    let mut table = [0; 256];
    let mut i = 1;
    while i < 256 {
        let (base, low, high, alpha) = match (i & 0x80 != 0, i & 0x08 != 0) {
            (false, false) if i & 0x70 == 0 => (0, 0xff, 0, 0x3f),
            (false, false) => (0, 0x55, 0xaa, 0xff),
            (false, true) => (0, 0x55, 0xaa, 0x7f),
            (true, false) => (0x7f, 0x2b, 0x55, 0xff),
            (true, true) => (0, 0x2b, 0x55, 0xff),
        };
        let steps = [base, low, high];
        table[i] = argb(
            alpha,
            channel(i, 0, steps),
            channel(i, 1, steps),
            channel(i, 2, steps),
        );
        i += 1;
    }
    table
}

/// One CLUT entry (8-bit Y, Cr, Cb, T) as the reference presents it: the
/// colour by ITU-R BT.601 in 1/1024 steps rounded to nearest, as other
/// subtitle palettes ([`YcbcrMatrix`]), and alpha `255 − T`, or 0 for Y = 0,
/// which EN 300 743 makes fully transparent. The colour of such an entry
/// still follows Y = 0.
pub(super) fn entry_word(y: u8, cr: u8, cb: u8, t: u8) -> u32 {
    // As a product rather than a branch, the conversion stays one path.
    let alpha = (255 - t) * u8::from(y != 0);
    YcbcrMatrix::BT601.argb(y, cr, cb, alpha, ChannelRounding::Nearest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversion_matches_the_reference() {
        // (Y, Cr, Cb, T) and the word the reference presents.
        for (y, cr, cb, t, word) in [
            (16, 128, 128, 0, 0xff000000),
            (17, 128, 128, 0, 0xff010101),
            (1, 128, 128, 0, 0xff000000),
            (235, 128, 128, 0, 0xffffffff),
            (255, 255, 255, 0, 0xffff7dff),
            (255, 0, 0, 255, 0x004aff14),
            (128, 0, 128, 0, 0xff00ea82),
            (128, 128, 0, 0, 0xff82b500),
            (128, 255, 128, 0, 0xffff1b82),
            (128, 128, 255, 0, 0xff8251ff),
            (128, 128, 128, 128, 0x7f828282),
            (128, 128, 128, 255, 0x00828282),
            (16, 240, 16, 0, 0xffb30000),
            (235, 16, 240, 0, 0xff4cffff),
            // Y = 0: transparent, the colour still converted.
            (0, 129, 166, 101, 0x0000003a),
            (0, 224, 39, 51, 0x00870000),
        ] {
            assert_eq!(entry_word(y, cr, cb, t), word, "{y} {cr} {cb} {t}");
        }
    }

    #[test]
    fn default_tables_match_the_reference() {
        assert_eq!(
            DEFAULT.get(Depth::Two),
            [0, 0xffffffff, 0xff000000, 0xff7f7f7f]
        );
        assert_eq!(
            DEFAULT.get(Depth::Four),
            [
                0, 0xffff0000, 0xff00ff00, 0xffffff00, 0xff0000ff, 0xffff00ff, 0xff00ffff,
                0xffffffff, 0xff000000, 0xff7f0000, 0xff007f00, 0xff7f7f00, 0xff00007f, 0xff7f007f,
                0xff007f7f, 0xff7f7f7f
            ]
        );
        let eight = DEFAULT.get(Depth::Eight);
        for (i, word) in [
            (0, 0),
            (1, 0x3fff0000),
            (7, 0x3fffffff),
            (8, 0x7f000000),
            (9, 0x7f550000),
            (15, 0x7f555555),
            (16, 0xffaa0000),
            (17, 0xffff0000),
            (24, 0x7faa0000),
            (25, 0x7fff0000),
            (127, 0x7fffffff),
            (128, 0xff7f7f7f),
            (129, 0xffaa7f7f),
            (136, 0xff000000),
            (137, 0xff2b0000),
            (144, 0xffd47f7f),
            (152, 0xff550000),
            (153, 0xff800000),
            (255, 0xff808080),
        ] {
            assert_eq!(eight[i], word, "entry {i}");
        }
        // The whole observed 8-bit table, folded.
        let fold = eight.iter().fold(0u64, |fold, &w| {
            fold.wrapping_mul(31).wrapping_add(u64::from(w))
        });
        assert_eq!(fold, 0x52ed2feec355d280);
    }

    #[test]
    fn an_entry_goes_to_the_first_flagged_table_that_has_it() {
        let mut tables = DEFAULT.clone();
        // 2- and 8-bit flags: the 2-bit table has entry 3.
        tables.set(3, 4 | 1, 7);
        // 4- and 8-bit flags: entry 20 only exists in the 8-bit table.
        tables.set(20, 2 | 1, 9);
        // 2- and 4-bit flags: no table of those has entry 30.
        tables.set(30, 4 | 2, 11);
        assert_eq!(tables.get(Depth::Two)[3], 7);
        assert_eq!(tables.get(Depth::Eight)[3], DEFAULT.get(Depth::Eight)[3]);
        assert_eq!(tables.get(Depth::Eight)[20], 9);
        assert_eq!(tables.get(Depth::Eight)[30], DEFAULT.get(Depth::Eight)[30]);
        assert_eq!(tables.get(Depth::Four), DEFAULT.get(Depth::Four));
    }
}
