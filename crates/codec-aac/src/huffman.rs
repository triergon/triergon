//! Table-driven Huffman decoding (two-level lookup) for all AAC / SBR / PS codebooks.

use crate::huffman_probed as probed;
use crate::huffman_tables as t;
use std::sync::LazyLock;
use triergon_bitstream::CachedBitReader;

/// Two-level lookup table. Primary table indexed by the next `PRIMARY` bits.
/// Entry encoding (u32): bits 0..5 = code length (0 = invalid / escape to subtable),
/// bit 6 = subtable flag, bits 8.. = symbol (or subtable offset).
pub(crate) struct Vlc {
    primary_bits: u32,
    table: Vec<u32>,
    sub_bits: u32,
}

const SUB_FLAG: u32 = 1 << 6;

/// Entries of the lookup table of `codes` indexed by `primary_bits`: the primary table and
/// one secondary table per primary prefix of the longer codes. A `const fn`, so each book's
/// size is computed when the crate compiles (`vlc!`).
pub(crate) const fn table_len(codes: &[(u32, u8)], primary_bits: u32) -> usize {
    let mut max_len = 1;
    let mut i = 0;
    while i < codes.len() {
        if codes[i].1 as u32 > max_len {
            max_len = codes[i].1 as u32;
        }
        i += 1;
    }
    let primary_bits = if primary_bits < max_len {
        primary_bits
    } else {
        max_len
    };
    let mut subs = 0;
    i = 0;
    while i < codes.len() {
        if codes[i].1 as u32 > primary_bits {
            // count each prefix at its first long code
            let mut j = 0;
            while j < i
                && !(codes[j].1 as u32 > primary_bits
                    && prefix(codes[j], primary_bits) == prefix(codes[i], primary_bits))
            {
                j += 1;
            }
            if j == i {
                subs += 1;
            }
        }
        i += 1;
    }
    (1usize << primary_bits) + (subs << (max_len - primary_bits))
}

/// The first `primary_bits` bits of a code longer than that.
const fn prefix((code, len): (u32, u8), primary_bits: u32) -> u32 {
    code >> (len as u32 - primary_bits)
}

/// The lookup table of a static book, sized when the crate compiles.
macro_rules! vlc {
    ($codes:expr, $bits:expr) => {
        Vlc::new(&$codes, $bits, const { table_len(&$codes, $bits) })
    };
}

impl Vlc {
    /// The lookup table of `codes`, `entries` long (`table_len`).
    pub(crate) fn new(codes: &[(u32, u8)], primary_bits: u32, entries: usize) -> Vlc {
        let max_len = codes.iter().map(|c| c.1 as u32).max().unwrap_or(1);
        let primary_bits = primary_bits.min(max_len);
        let sub_bits = max_len.saturating_sub(primary_bits);
        let mut table = vec![0u32; entries];
        let mut next = 1usize << primary_bits;
        for (sym, &(code, len)) in codes.iter().enumerate() {
            let len = len as u32;
            if len == 0 {
                continue;
            }
            if len <= primary_bits {
                let base = (code << (primary_bits - len)) as usize;
                for e in &mut table[base..base + (1usize << (primary_bits - len))] {
                    *e = ((sym as u32) << 8) | len;
                }
            } else {
                let prefix = (code >> (len - primary_bits)) as usize;
                let off = if table[prefix] & SUB_FLAG != 0 {
                    (table[prefix] >> 8) as usize
                } else {
                    let off = next;
                    next += 1usize << sub_bits;
                    table[prefix] = ((off as u32) << 8) | SUB_FLAG;
                    off
                };
                let rem = len - primary_bits;
                let low = code & ((1u32 << rem) - 1);
                let base = off + ((low << (sub_bits - rem)) as usize);
                for e in &mut table[base..base + (1usize << (sub_bits - rem))] {
                    *e = ((sym as u32) << 8) | len;
                }
            }
        }
        debug_assert_eq!(next, entries, "table_len");
        Vlc {
            primary_bits,
            table,
            sub_bits,
        }
    }

    /// Decode one symbol. Returns `None` on an invalid code.
    #[inline(always)]
    pub(crate) fn decode(&self, br: &mut CachedBitReader<'_>) -> Option<u32> {
        let bits = br.peek32();
        let e = self.table[(bits >> (32 - self.primary_bits)) as usize];
        if e & SUB_FLAG == 0 {
            let len = e & 0x3f;
            if len == 0 {
                return None;
            }
            br.skip(len as usize);
            return Some(e >> 8);
        }
        let off = (e >> 8) as usize;
        let idx = ((bits << self.primary_bits) >> (32 - self.sub_bits)) as usize;
        let e2 = self.table[off + idx];
        let len = e2 & 0x3f;
        if len == 0 {
            return None;
        }
        br.skip(len as usize);
        Some(e2 >> 8)
    }
}

/// Spectral codebook: VLC plus unpacked tuple values per symbol.
pub(crate) struct SpectralBook {
    pub(crate) vlc: Vlc,
    /// Packed values: for quads 4 x i8, for pairs 2 x i8 (y, z) in bytes 0, 1.
    pub(crate) values: Vec<[i8; 4]>,
    /// The same values inverse quantised, sign(v) |v|^(4/3) (before the escape of book 11).
    pub(crate) fvalues: Vec<[f32; 4]>,
    /// Joint codeword + sign bit lookup on the next `FAST_BITS` bits (0 = not resolvable,
    /// use `vlc`): bits 0..5 = bits consumed, field i (6-bit signed value) at bits 8 + 6i.
    pub(crate) fast: Vec<u32>,
    pub(crate) unsigned: bool,
    pub(crate) quad: bool,
}

pub(crate) struct Books {
    pub(crate) scalefactor: Vlc,
    pub(crate) spectral: [SpectralBook; 11],
    pub(crate) sbr: SbrBooks,
    pub(crate) ps: PsBooks,
}

// Keep each book's name beside its codewords and primary lookup width.
macro_rules! extension_books {
    ($name:ident { $($field:ident: $codes:path, $bits:expr;)+ }) => {
        pub(crate) struct $name {
            $(pub(crate) $field: Vlc,)+
        }

        impl $name {
            fn new() -> Self {
                Self { $($field: vlc!($codes, $bits),)+ }
            }
        }
    };
}

extension_books!(SbrBooks {
    envelope_fine_time: t::SBR_T_ENV15, 10;
    envelope_fine_frequency: t::SBR_F_ENV15, 10;
    balance_fine_time: t::SBR_T_ENVBAL15, 10;
    balance_fine_frequency: t::SBR_F_ENVBAL15, 10;
    envelope_coarse_time: t::SBR_T_ENV30, 10;
    envelope_coarse_frequency: t::SBR_F_ENV30, 10;
    balance_coarse_time: t::SBR_T_ENVBAL30, 10;
    balance_coarse_frequency: probed::SBR_F_ENVBAL30, 10;
    noise_time: t::SBR_T_NOISE30, 10;
    noise_balance_time: t::SBR_T_NOISEBAL30, 10;
});

extension_books!(PsBooks {
    iid_coarse_frequency: probed::IID_DF, 9;
    iid_coarse_time: probed::IID_DT, 9;
    iid_fine_frequency: probed::IID_DF_FINE, 9;
    iid_fine_time: probed::IID_DT_FINE, 9;
    icc_frequency: probed::ICC_DF, 9;
    icc_time: probed::ICC_DT, 9;
    ipd_frequency: probed::IPD_DF, 5;
    ipd_time: probed::IPD_DT, 5;
    opd_frequency: probed::OPD_DF, 5;
    opd_time: probed::OPD_DT, 5;
});

/// The lookup table sizes of spectral books 1 to 11, computed when the crate compiles.
const SPECTRAL_ENTRIES: [usize; 11] = [
    table_len(&t::SPECTRUM_1, 9),
    table_len(&t::SPECTRUM_2, 9),
    table_len(&t::SPECTRUM_3, 9),
    table_len(&t::SPECTRUM_4, 9),
    table_len(&t::SPECTRUM_5, 9),
    table_len(&t::SPECTRUM_6, 9),
    table_len(&t::SPECTRUM_7, 9),
    table_len(&t::SPECTRUM_8, 9),
    table_len(&t::SPECTRUM_9, 9),
    table_len(&t::SPECTRUM_10, 9),
    table_len(&t::SPECTRUM_11, 9),
];

fn spectral_book(n: usize) -> SpectralBook {
    let (codes, unsigned, quad, modulo, offset): (&[(u32, u8)], bool, bool, i32, i32) = match n {
        1 => (&t::SPECTRUM_1, false, true, 3, 1),
        2 => (&t::SPECTRUM_2, false, true, 3, 1),
        3 => (&t::SPECTRUM_3, true, true, 3, 0),
        4 => (&t::SPECTRUM_4, true, true, 3, 0),
        5 => (&t::SPECTRUM_5, false, false, 9, 4),
        6 => (&t::SPECTRUM_6, false, false, 9, 4),
        7 => (&t::SPECTRUM_7, true, false, 8, 0),
        8 => (&t::SPECTRUM_8, true, false, 8, 0),
        9 => (&t::SPECTRUM_9, true, false, 13, 0),
        10 => (&t::SPECTRUM_10, true, false, 13, 0),
        _ => (&t::SPECTRUM_11, true, false, 17, 0),
    };
    let mut values = Vec::with_capacity(codes.len());
    for i in 0..codes.len() as i32 {
        if quad {
            let w = i / 27 - offset;
            let x = (i / 9) % 3 - offset;
            let y = (i / 3) % 3 - offset;
            let z = i % 3 - offset;
            values.push([w as i8, x as i8, y as i8, z as i8]);
        } else {
            let y = i / modulo - offset;
            let z = i % modulo - offset;
            values.push([y as i8, z as i8, 0, 0]);
        }
    }
    let fvalues = values
        .iter()
        .map(|v| {
            v.map(|q| {
                (q.unsigned_abs() as f64).powf(4.0 / 3.0) as f32 * if q < 0 { -1.0 } else { 1.0 }
            })
        })
        .collect();
    let fast = fast_table(codes, &values, unsigned, if quad { 4 } else { 2 });
    SpectralBook {
        vlc: Vlc::new(codes, 9, SPECTRAL_ENTRIES[n.min(11) - 1]),
        values,
        fvalues,
        fast,
        unsigned,
        quad,
    }
}

/// Index width of `SpectralBook::fast`.
pub(crate) const FAST_BITS: u32 = 10;

/// Value field `i` of a `SpectralBook::fast` entry.
#[inline(always)]
pub(crate) fn fast_field(e: u32, i: usize) -> i32 {
    ((e << (18 - 6 * i)) as i32) >> 26
}

fn fast_table(codes: &[(u32, u8)], values: &[[i8; 4]], unsigned: bool, n: usize) -> Vec<u32> {
    let mut t = vec![0u32; 1 << FAST_BITS];
    for (sym, &(code, len)) in codes.iter().enumerate() {
        let v = values[sym];
        let nz: Vec<usize> = (0..n).filter(|&i| v[i] != 0).collect();
        let nsign = if unsigned { nz.len() as u32 } else { 0 };
        let total = len as u32 + nsign;
        if total > FAST_BITS {
            continue;
        }
        // sign bits follow the codeword, one per non-zero value, MSB first; 1 = negative
        for signs in 0..1u32 << nsign {
            let mut e = total;
            for (i, &vi) in v.iter().enumerate().take(n) {
                let mut x = vi as i32;
                if let Some(p) = nz.iter().position(|&j| j == i).filter(|_| unsigned)
                    && signs >> (nsign - 1 - p as u32) & 1 == 1
                {
                    x = -x;
                }
                e |= ((x as u32) & 63) << (8 + 6 * i);
            }
            let prefix = ((code << nsign) | signs) << (FAST_BITS - total);
            for slot in &mut t[prefix as usize..(prefix + (1 << (FAST_BITS - total))) as usize] {
                *slot = e;
            }
        }
    }
    t
}

pub(crate) fn books() -> &'static Books {
    static BOOKS: LazyLock<Books> = LazyLock::new(|| Books {
        scalefactor: vlc!(t::SCALEFACTOR, 9),
        spectral: core::array::from_fn(|i| spectral_book(i + 1)),
        sbr: SbrBooks::new(),
        ps: PsBooks::new(),
    });
    &BOOKS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(name: &str, codes: &[(u32, u8)]) {
        // Kraft equality (complete code) and prefix freedom.
        let max = codes.iter().map(|c| c.1).max().unwrap() as u32;
        let mut sum: u128 = 0;
        for &(c, l) in codes {
            assert!(c < (1u32 << l), "{name}: code too long");
            sum += 1u128 << (max - l as u32);
        }
        assert_eq!(sum, 1u128 << max, "{name}: Kraft sum");
        let mut v: Vec<(u32, u8)> = codes.to_vec();
        v.sort_by_key(|&(c, l)| ((c as u64) << (32 - l as u32), l));
        for w in v.windows(2) {
            let (a, la) = w[0];
            let (b, lb) = w[1];
            if la <= lb {
                assert_ne!(b >> (lb - la), a, "{name}: prefix conflict");
            }
        }
        // Every symbol decodes back to itself.
        let vlc = Vlc::new(codes, 9, table_len(codes, 9));
        for (sym, &(c, l)) in codes.iter().enumerate() {
            let word = (c as u64) << (40 - l as u32);
            let bytes = word.to_be_bytes();
            let mut br = CachedBitReader::new(&bytes[3..]);
            assert_eq!(vlc.decode(&mut br), Some(sym as u32), "{name} sym {sym}");
            assert_eq!(br.position(), l as usize);
        }
    }

    #[test]
    fn probed_books_decode_the_reference_values() {
        // (book, wire word, length, value) observed from the reference decoder by
        // harness/codecs/aac/ps (recover_huff.py, recover_ipdopd.py,
        // recover_sbr_envbal.py); the symbol is the value plus the book's offset
        let cases: [(&Vlc, u32, usize, i32, i32); 6] = [
            (
                &books().sbr.balance_coarse_frequency,
                0b1111111110111,
                13,
                -12,
                12,
            ),
            (
                &books().sbr.balance_coarse_frequency,
                0b11111111111111,
                14,
                12,
                12,
            ),
            (&books().sbr.balance_coarse_frequency, 0b0, 1, 0, 12),
            (&books().ps.ipd_frequency, 0b0111, 4, 7, 0),
            (&books().ps.ipd_time, 0b00011, 5, 3, 0),
            (&books().ps.opd_frequency, 0b01111, 5, 4, 0),
        ];
        for (vlc, wire, len, value, offset) in cases {
            let trailing = u16::MAX >> len;
            let bytes = (((wire as u16) << (16 - len)) | trailing).to_be_bytes();
            let mut reader = CachedBitReader::new(&bytes);
            assert_eq!(vlc.decode(&mut reader), Some((value + offset) as u32));
            assert_eq!(reader.position(), len);
        }
    }

    #[test]
    fn all_codebooks_complete_and_prefix_free() {
        check("sf", &t::SCALEFACTOR);
        for (i, c) in [
            &t::SPECTRUM_1[..],
            &t::SPECTRUM_2,
            &t::SPECTRUM_3,
            &t::SPECTRUM_4,
            &t::SPECTRUM_5,
            &t::SPECTRUM_6,
            &t::SPECTRUM_7,
            &t::SPECTRUM_8,
            &t::SPECTRUM_9,
            &t::SPECTRUM_10,
            &t::SPECTRUM_11,
        ]
        .iter()
        .enumerate()
        {
            check(&format!("cb{}", i + 1), c);
        }
        for c in [
            &t::SBR_T_ENV15[..],
            &t::SBR_F_ENV15,
            &t::SBR_T_ENVBAL15,
            &t::SBR_F_ENVBAL15,
            &t::SBR_T_ENV30,
            &t::SBR_F_ENV30,
            &t::SBR_T_ENVBAL30,
            &probed::SBR_F_ENVBAL30,
            &t::SBR_T_NOISE30,
            &t::SBR_T_NOISEBAL30,
        ] {
            check("sbr", c);
        }
        for c in [
            &probed::IID_DF[..],
            &probed::IID_DT,
            &probed::IID_DF_FINE,
            &probed::IID_DT_FINE,
            &probed::ICC_DF,
            &probed::ICC_DT,
            &probed::IPD_DF,
            &probed::IPD_DT,
            &probed::OPD_DF,
            &probed::OPD_DT,
        ] {
            check("ps", c);
        }
    }
}
