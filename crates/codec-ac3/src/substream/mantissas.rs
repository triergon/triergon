//! Mantissa unpacking (7.3) including the E-AC-3 adaptive hybrid transform (Annex E
//! 3.4).

use core::array::from_fn;

use super::{Aht, CPL, LFE, NCH, NoiseMode, Substream};
use crate::DecoderOptions;
use crate::compat::ffmpeg::Policy;
use crate::noise::Rng;
use crate::quant::{EXP_SCALE, GROUP_TABLES};
use crate::spec_tables::{
    VQ_HEBAP1, VQ_HEBAP2, VQ_HEBAP3, VQ_HEBAP4, VQ_HEBAP5, VQ_HEBAP6, VQ_HEBAP7,
};
use crate::tables::{
    BAP_BITS, GAQ_A1, GAQ_A2, GAQ_A4, GAQ_B2_NEG, GAQ_B2_POS, GAQ_B4_NEG, GAQ_B4_POS, HEBAP_BITS,
    frac16,
};
use triergon_bitstream::BitReader;

/// Per-block mantissa group state (7.3.5): groups are shared across exponent sets. Each
/// grouped quantizer keeps its current group and how many of its values were used.
#[derive(Clone, Copy)]
struct Groups {
    g1: [i32; 3],
    used1: usize,
    g2: [i32; 3],
    used2: usize,
    g4: [i32; 2],
    used4: usize,
}

impl Groups {
    fn new() -> Self {
        Groups {
            g1: [0; 3],
            used1: 3,
            g2: [0; 3],
            used2: 3,
            g4: [0; 2],
            used4: 2,
        }
    }
}

/// Gain-adaptive quantization mode (Annex E Table E3.3).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Gaq {
    Scalar,
    Double,
    Quadruple,
    Grouped,
}

impl Gaq {
    fn read(br: &mut BitReader<'_>) -> Self {
        match br.read(2) {
            0 => Self::Scalar,
            1 => Self::Double,
            2 => Self::Quadruple,
            _ => Self::Grouped,
        }
    }

    /// The first quantizer above 7 that carries no gain.
    fn end_hebap(self) -> u8 {
        match self {
            Self::Scalar | Self::Double => 12,
            Self::Quadruple | Self::Grouped => 17,
        }
    }

    /// Reads the log2 gains (0, 1 or 2) of `active` bins, in bin order.
    fn read_gains(self, br: &mut BitReader<'_>, active: usize) -> [u8; 256] {
        let mut gains = [0u8; 256];
        match self {
            Self::Scalar => {}
            Self::Double | Self::Quadruple => {
                let gain = if self == Self::Double { 1 } else { 2 };
                for v in gains.iter_mut().take(active) {
                    *v = if br.bit() { gain } else { 0 };
                }
            }
            Self::Grouped => {
                for group in gains.chunks_mut(3).take(active.div_ceil(3)) {
                    let code = br.read(5) as u8;
                    for (v, digit) in group.iter_mut().zip([code / 9, code % 9 / 3, code % 3]) {
                        *v = digit.min(2);
                    }
                }
            }
        }
        gains
    }
}

/// The six coefficients of vector-quantized `hebap` 1 to 7 (Tables E4.1 to E4.7).
fn aht_vector(hebap: usize, index: usize, policy: Policy) -> [f32; 6] {
    let row: &[i16; 6] = match hebap {
        1 => &VQ_HEBAP1[index],
        2 => &VQ_HEBAP2[index],
        3 => &VQ_HEBAP3[index],
        // The reference decodes index i with Table E4.4 row i + 1 and index 31 as zero
        // (observed on its output).
        4 if policy == Policy::Reference => VQ_HEBAP4.get(index + 1).unwrap_or(&[0; 6]),
        4 => &VQ_HEBAP4[index],
        5 => &VQ_HEBAP5[index],
        6 => &VQ_HEBAP6[index],
        _ => &VQ_HEBAP7[index],
    };
    row.map(|v| f32::from(v) / 32768.0)
}

impl Substream {
    pub(super) fn unpack_mantissas(
        &mut self,
        br: &mut BitReader<'_>,
        blk: usize,
        rng: &mut Rng,
        options: DecoderOptions,
    ) {
        let mut grouped = Groups::new();
        let mut coupling_read = false;
        for ch in 0..self.nfchans {
            self.unpack_channel::<NCH>(br, ch, blk, rng, options, &mut grouped);
            if self.coupling.active && self.coupling.channels[ch] && !coupling_read {
                // Coupling data follow the first channel that uses them.
                self.unpack_channel::<CPL>(br, CPL, blk, rng, options, &mut grouped);
                coupling_read = true;
            }
        }
        if self.lfeon {
            self.unpack_channel::<LFE>(br, LFE, blk, rng, options, &mut grouped);
        }
    }

    #[inline(always)]
    // Passing channel decisions as closures adds 1.895820% instructions on 5.1 E-AC-3.
    fn unpack_channel<const SLOT: usize>(
        &mut self,
        br: &mut BitReader<'_>,
        ch: usize,
        blk: usize,
        rng: &mut Rng,
        options: DecoderOptions,
        grouped: &mut Groups,
    ) {
        if self.aht[ch].enabled() {
            self.decode_aht(br, ch, blk, rng, options);
            return;
        }
        let (start, end, dither) = match SLOT {
            // Reference coupling draws once even when no output channel keeps the noise.
            CPL => (self.coupling.start, self.coupling.end, rng.compatible()),
            LFE => (0, 7, false),
            _ => (
                0,
                self.end_bin[ch],
                self.dither_flags[ch] && options.noise == NoiseMode::Normal,
            ),
        };
        read_mantissas(
            br,
            &self.bap[ch][start..end],
            &self.exponents[ch][start..end],
            dither,
            rng,
            grouped,
            &mut self.icoef[ch][start..end],
        );
    }

    // Rare; kept out of the mantissa loop that every channel runs.
    #[inline(never)]
    fn decode_aht(
        &mut self,
        br: &mut BitReader<'_>,
        ch: usize,
        blk: usize,
        rng: &mut Rng,
        options: DecoderOptions,
    ) {
        let noise = options.noise;
        let specification = options.compat == Policy::Specification;
        if self.aht[ch] == Aht::Pending {
            let input_noise = if specification { NoiseMode::Off } else { noise };
            self.read_aht_channel(br, ch, rng, input_noise, options.compat);
            self.aht[ch] = Aht::Ready;
        }
        self.apply_aht(ch, blk, rng, noise, specification);
    }

    fn read_aht_channel(
        &mut self,
        br: &mut BitReader<'_>,
        ch: usize,
        rng: &mut Rng,
        noise: NoiseMode,
        policy: Policy,
    ) {
        let bins = self.start_bin[ch]..self.end_bin[ch];
        let gaq = Gaq::read(br);
        self.features.gaq |= gaq != Gaq::Scalar;
        let with_gain = 8..gaq.end_hebap();
        let active = bins
            .clone()
            .filter(|&bin| with_gain.contains(&self.bap[ch][bin]))
            .count();
        let gains = gaq.read_gains(br, active);
        let mut gains = gains.iter();
        for bin in bins {
            let hebap = self.bap[ch][bin];
            let h = usize::from(hebap);
            let x: [f32; 6] = match hebap {
                // Compatibility fills the six AHT coefficients before the inverse DCT.
                0 if noise == NoiseMode::Normal => from_fn(|_| rng.aht_coefficient()),
                0 => [0.0; 6],
                1..8 => aht_vector(h, br.read(HEBAP_BITS[h].into()) as usize, policy),
                _ => {
                    let gain = if with_gain.contains(&hebap) {
                        gains.next().copied().unwrap_or(0)
                    } else {
                        0
                    };
                    from_fn(|_| gaq_mantissa(br, h, HEBAP_BITS[h].into(), gain))
                }
            };
            for (row, block) in AHT_IDCT.iter().zip(&mut self.aht_coef[ch]) {
                let sum = row.iter().zip(x).fold(0f32, |sum, (&a, x)| sum + a * x);
                block[bin] = sum * 8_388_608.0;
            }
        }
    }

    fn apply_aht(
        &mut self,
        ch: usize,
        blk: usize,
        rng: &mut Rng,
        noise: NoiseMode,
        specification: bool,
    ) {
        let (start, end) = (self.start_bin[ch], self.end_bin[ch]);
        let src = &self.aht_coef[ch][blk];
        let dither = ch < CPL && self.dither_flags[ch] && noise == NoiseMode::Normal;
        for bin in start..end {
            let coefficient = if specification && self.bap[ch][bin] == 0 {
                if dither { rng.dither_q23() } else { 0 }
            } else {
                round_to_i32(src[bin])
            };
            self.icoef[ch][bin] = coefficient >> self.exponents[ch][bin];
        }
    }
}

/// `x.round() as i32`: nearest, halves away from zero, saturating, NaN to zero. ARMv7
/// has no rounding instruction, so `f32::round` is a library call there; the conversion
/// toward zero is one instruction. `x - t` is exact: for |x| < 2^23 both are multiples of
/// the ulp of `x` and differ by less than 1, and above that `x` is an integer.
#[inline]
fn round_to_i32(x: f32) -> i32 {
    let t = x as i32;
    let f = x - t as f32;
    t.saturating_add(i32::from(f >= 0.5) - i32::from(f <= -0.5))
}

static AHT_IDCT: std::sync::LazyLock<[[f32; 6]; 6]> =
    std::sync::LazyLock::new(crate::quant::aht_idct_matrix);

/// Unpacks the mantissas of a run of bins (7.3) as Q23 integers shifted by the exponent.
/// Local state, zipped bins and 32-bit reads save up to 3% of ARMv7 instructions.
#[inline]
fn read_mantissas(
    br: &mut BitReader<'_>,
    bap: &[u8],
    exps: &[u8],
    dither: bool,
    rng: &mut Rng,
    groups: &mut Groups,
    out: &mut [i32],
) {
    let t = &GROUP_TABLES;
    let mut r = *br;
    let mut g = *groups;
    for ((&b, &e), out) in bap.iter().zip(exps).zip(out) {
        let m = match b {
            0 => {
                if dither {
                    rng.dither_q23()
                } else {
                    0
                }
            }
            1 => grouped(&mut r, &mut g.g1, &mut g.used1, 5, &t.g1),
            2 => grouped(&mut r, &mut g.g2, &mut g.used2, 7, &t.g2),
            3 => t.b3[r.read(3) as usize],
            4 => grouped(&mut r, &mut g.g4, &mut g.used4, 7, &t.g4),
            5 => t.b5[r.read(4) as usize],
            _ => {
                // At most 16 bits: the top 32 of the window hold them.
                let bits = u32::from(BAP_BITS[usize::from(b & 15)]);
                let v = (r.peek32() as i32) >> (32 - bits);
                r.skip(bits as usize);
                v << (24 - bits)
            }
        };
        *out = m >> e;
    }
    *br = r;
    *groups = g;
}

/// Expands a group code whenever the previous group has no coefficients left.
#[inline(always)]
fn grouped<const DIGITS: usize>(
    reader: &mut BitReader<'_>,
    values: &mut [i32; DIGITS],
    used: &mut usize,
    width: u32,
    table: &[[i32; DIGITS]],
) -> i32 {
    if *used >= DIGITS {
        *values = table[reader.read(width) as usize];
        *used = 0;
    }
    *used += 1;
    values[*used - 1]
}

/// One gain-adaptive-quantized AHT mantissa (Annex E 3.4.4.2, Tables E3.5/E3.6).
#[inline]
fn gaq_mantissa(br: &mut BitReader<'_>, hebap: usize, m: u32, gain_log: u8) -> f32 {
    let idx = hebap - 8;
    if gain_log == 0 {
        let x = br.read_signed(m) as f32 * EXP_SCALE[(m - 1) as usize];
        return x + frac16(GAQ_A1[idx] as u16) * x;
    }
    let (short, long, atten, a, positive, negative) = if gain_log == 1 {
        (m - 1, m - 1, 0.5, GAQ_A2[idx], GAQ_B2_POS, GAQ_B2_NEG[idx])
    } else {
        (m - 2, m, 0.25, GAQ_A4[idx], GAQ_B4_POS, GAQ_B4_NEG[idx])
    };
    let s = br.read_signed(short);
    if s != -(1 << (short - 1)) {
        return s as f32 * EXP_SCALE[(short - 1) as usize] * atten;
    }
    let x = br.read_signed(long) as f32 * EXP_SCALE[(long - 1) as usize];
    x + frac16(a) * x + frac16(if x >= 0.0 { positive } else { negative })
}

#[cfg(test)]
mod tests {
    use super::{Aht, BitReader, DecoderOptions, Policy, Rng, Substream};

    #[test]
    fn aht_zero_bit_bins_obey_the_block_dither_flag() {
        let mut substream = Substream::new();
        let mut options = DecoderOptions::default();
        substream.end_bin[0] = 2;
        substream.bap[0][1] = 1;
        substream.aht[0] = Aht::Ready;
        substream.aht_coef[0][0][1] = 2.0;

        let mut noise = Rng::new(false);
        let mut bits = BitReader::new(&[0; crate::PAD]);
        substream.decode_aht(&mut bits, 0, 0, &mut noise, options);
        assert_eq!(substream.icoef[0][..2], [0, 2]);
        substream.dither_flags[0] = true;
        substream.decode_aht(&mut bits, 0, 0, &mut noise, options);
        assert_ne!(substream.icoef[0][0], 0);
        assert_eq!(substream.icoef[0][1], 2);

        options.compat = Policy::Reference;
        substream.aht_coef[0][0][0] = 1.0;
        substream.decode_aht(&mut bits, 0, 0, &mut noise, options);
        assert_eq!(substream.icoef[0][..2], [1, 2]);
    }

    use super::round_to_i32;

    #[test]
    fn rounding_matches_the_library_round() {
        let edges = [
            0.0,
            -0.0,
            0.5,
            -0.5,
            1.5,
            -1.5,
            2.5,
            0.499_999_97,
            -0.499_999_97,
            8_388_607.5,
            -8_388_607.5,
            8_388_608.0,
            2_147_483_520.0,
            2_147_483_648.0,
            -2_147_483_648.0,
            -2_147_483_904.0,
            1e20,
            -1e20,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NAN,
        ];
        let mut bits = 0x1234_5678u32;
        let random = (0..1 << 20).map(|_| {
            bits ^= bits << 13;
            bits ^= bits >> 17;
            bits ^= bits << 5;
            f32::from_bits(bits)
        });
        for x in edges.into_iter().chain(random) {
            assert_eq!(round_to_i32(x), x.round() as i32, "{x:e}");
        }
    }
}
