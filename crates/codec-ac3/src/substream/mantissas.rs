//! Mantissa unpacking (7.3) including the E-AC-3 adaptive hybrid transform (Annex E
//! 3.4).

use super::{Aht, CPL, LFE, NoiseMode, Substream};
use crate::DecoderOptions;
use crate::compat::ffmpeg::Policy;
use crate::noise::Rng;
use crate::quant::{EXP_SCALE, GroupTables};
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
#[repr(u8)]
enum Gaq {
    Scalar,
    Double,
    Quadruple,
    Grouped,
}

impl Substream {
    pub(super) fn unpack_mantissas(
        &mut self,
        br: &mut BitReader<'_>,
        blk: usize,
        rng: &mut Rng,
        options: DecoderOptions,
        groups: &GroupTables,
    ) {
        let noise = options.noise;
        let mut g = Groups::new();
        let mut got_cpl = false;
        for ch in 0..self.nfchans {
            if self.aht[ch].enabled() {
                self.decode_aht(br, ch, blk, rng, options);
            } else {
                let (dith, end) = (
                    self.dithflag[ch] && noise == NoiseMode::Normal,
                    self.endmant[ch],
                );
                read_mantissas(
                    br,
                    &self.bap[ch][..end],
                    &self.exps[ch][..end],
                    dith,
                    rng,
                    groups,
                    &mut g,
                    &mut self.icoef[ch][..end],
                );
            }
            if self.cplinu && self.chincpl[ch] && !got_cpl {
                got_cpl = true;
                if self.aht[CPL].enabled() {
                    self.decode_aht(br, CPL, blk, rng, options);
                } else {
                    let (s, e) = (self.coupling.start, self.coupling.end);
                    // Compatible coupling draws once here, even if every channel
                    // suppresses the resulting noise during decoupling.
                    read_mantissas(
                        br,
                        &self.bap[CPL][s..e],
                        &self.exps[CPL][s..e],
                        rng.compatible(),
                        rng,
                        groups,
                        &mut g,
                        &mut self.icoef[CPL][s..e],
                    );
                }
            }
        }
        if self.lfeon {
            if self.aht[LFE].enabled() {
                self.decode_aht(br, LFE, blk, rng, options);
            } else {
                read_mantissas(
                    br,
                    &self.bap[LFE][..7],
                    &self.exps[LFE][..7],
                    false,
                    rng,
                    groups,
                    &mut g,
                    &mut self.icoef[LFE][..7],
                );
            }
        }
    }

    // Sharing the full channel unpacker adds 1.190721% instructions on E-AC-3 7.1.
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
        self.apply_aht(ch, blk);
        if specification && ch < CPL && self.dithflag[ch] && noise == NoiseMode::Normal {
            self.dither_aht_bins(ch, rng);
        }
    }

    fn read_aht_channel(
        &mut self,
        br: &mut BitReader<'_>,
        ch: usize,
        rng: &mut Rng,
        noise: NoiseMode,
        policy: Policy,
    ) {
        let (start, end) = (self.strtmant[ch], self.endmant[ch]);
        let gaq = match br.read(2) {
            0 => Gaq::Scalar,
            1 => Gaq::Double,
            2 => Gaq::Quadruple,
            _ => Gaq::Grouped,
        };
        let endbap = match gaq {
            Gaq::Scalar | Gaq::Double => 12,
            Gaq::Quadruple | Gaq::Grouped => 17,
        };
        let hebap = &self.bap[ch];
        let mut active = 0usize;
        for bin in start..end {
            let h = hebap[bin];
            if h > 7 && h < endbap {
                active += 1;
            }
        }
        let nsections = match gaq {
            Gaq::Double | Gaq::Quadruple => active,
            Gaq::Grouped => active.div_ceil(3),
            Gaq::Scalar => 0,
        };
        if gaq != Gaq::Scalar {
            self.features.gaq = true;
        }
        // Gains in active-bin order; stored as log2 gain (0, 1, 2).
        let mut gains = [0u8; 256];
        match gaq {
            Gaq::Double | Gaq::Quadruple => {
                let g = if gaq == Gaq::Double { 1 } else { 2 };
                for v in gains.iter_mut().take(nsections) {
                    *v = if br.bit() { g } else { 0 };
                }
            }
            Gaq::Grouped => {
                for s in 0..nsections {
                    let grp = br.read(5) as usize;
                    let m = [grp / 9, (grp % 9) / 3, grp % 3];
                    for (k, &mv) in m.iter().enumerate() {
                        if 3 * s + k < 256 {
                            gains[3 * s + k] = (mv.min(2)) as u8;
                        }
                    }
                }
            }
            Gaq::Scalar => {}
        }
        let idct = &AHT_IDCT;
        let mut active_idx = 0usize;
        for bin in start..end {
            let h = hebap[bin] as usize;
            let mut x = [0f32; 6];
            if h == 0 {
                // Compatibility fills the six AHT coefficients before the inverse DCT.
                if noise == NoiseMode::Normal {
                    for xj in &mut x {
                        *xj = rng.aht_coefficient();
                    }
                }
            } else if h < 8 {
                let bits = HEBAP_BITS[h] as u32;
                let idx = br.read(bits) as usize;
                let row: &[i16; 6] = match h {
                    1 => &VQ_HEBAP1[idx],
                    2 => &VQ_HEBAP2[idx],
                    3 => &VQ_HEBAP3[idx],
                    // FFmpeg 9.0.2 compatibility (black-box observation): FFmpeg
                    // decodes hebap-4 index i with Table E4.4 row i + 1 and index 31 as zero.
                    4 if policy == Policy::Reference => VQ_HEBAP4.get(idx + 1).unwrap_or(&[0; 6]),
                    4 => &VQ_HEBAP4[idx],
                    5 => &VQ_HEBAP5[idx],
                    6 => &VQ_HEBAP6[idx],
                    _ => &VQ_HEBAP7[idx],
                };
                for j in 0..6 {
                    x[j] = row[j] as f32 / 32768.0;
                }
            } else {
                let m = HEBAP_BITS[h] as u32;
                let gain_log = if h < endbap as usize {
                    let g = gains[active_idx];
                    active_idx += 1;
                    g
                } else {
                    0
                };
                for xj in &mut x {
                    *xj = gaq_mantissa(br, h, m, gain_log);
                }
            }
            for (blk, row) in idct.iter().enumerate() {
                let mut s = 0f32;
                for j in 0..6 {
                    s += row[j] * x[j];
                }
                self.aht_coef[ch][blk][bin] = s * 8388608.0;
            }
        }
    }

    fn apply_aht(&mut self, ch: usize, blk: usize) {
        let (start, end) = (self.strtmant[ch], self.endmant[ch]);
        let src = &self.aht_coef[ch][blk];
        for bin in start..end {
            self.icoef[ch][bin] = round_to_i32(src[bin]) >> self.exps[ch][bin];
        }
    }

    /// Section 7.3.4 controls zero-bit dither per output block and channel.
    // Selecting the dither policy per bin adds 10.902558% instructions on E-AC-3 stereo SPX.
    fn dither_aht_bins(&mut self, ch: usize, rng: &mut Rng) {
        for bin in self.strtmant[ch]..self.endmant[ch] {
            if self.bap[ch][bin] == 0 {
                self.icoef[ch][bin] = rng.dither_q23() >> self.exps[ch][bin];
            }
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

/// Unpack the mantissas of a run of bins (7.3) as Q23 integers shifted by the exponent.
/// The reader and the group state are worked on as local copies so that they stay in
/// registers through the loop.
#[expect(
    clippy::too_many_arguments,
    reason = "the local copies of the reader and group state, passed in and back"
)]
#[inline]
fn read_mantissas(
    br: &mut BitReader<'_>,
    bap: &[u8],
    exps: &[u8],
    dither: bool,
    rng: &mut Rng,
    t: &GroupTables,
    groups: &mut Groups,
    out: &mut [i32],
) {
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
            1 => {
                if g.used1 >= 3 {
                    g.g1 = t.g1[r.read(5) as usize];
                    g.used1 = 0;
                }
                g.used1 += 1;
                g.g1[g.used1 - 1]
            }
            2 => {
                if g.used2 >= 3 {
                    g.g2 = t.g2[r.read(7) as usize];
                    g.used2 = 0;
                }
                g.used2 += 1;
                g.g2[g.used2 - 1]
            }
            3 => t.b3[r.read(3) as usize],
            4 => {
                if g.used4 >= 2 {
                    g.g4 = t.g4[r.read(7) as usize];
                    g.used4 = 0;
                }
                g.used4 += 1;
                g.g4[g.used4 - 1]
            }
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

/// One gain-adaptive-quantized AHT mantissa (Annex E 3.4.4.2, Tables E3.5/E3.6).
#[inline]
fn gaq_mantissa(br: &mut BitReader<'_>, hebap: usize, m: u32, gain_log: u8) -> f32 {
    let idx = hebap - 8;
    match gain_log {
        0 => {
            let x = br.read_signed(m) as f32 * EXP_SCALE[(m - 1) as usize];
            x + frac16(GAQ_A1[idx] as u16) * x
        }
        1 => {
            let sb = m - 1;
            let s = br.read_signed(sb);
            if s == -(1 << (sb - 1)) {
                let lb = m - 1;
                let x = br.read_signed(lb) as f32 * EXP_SCALE[(lb - 1) as usize];
                let b = if x >= 0.0 {
                    frac16(GAQ_B2_POS)
                } else {
                    frac16(GAQ_B2_NEG[idx])
                };
                x + frac16(GAQ_A2[idx]) * x + b
            } else {
                s as f32 * EXP_SCALE[(sb - 1) as usize] * 0.5
            }
        }
        _ => {
            let sb = m - 2;
            let s = br.read_signed(sb);
            if s == -(1 << (sb - 1)) {
                let lb = m;
                let x = br.read_signed(lb) as f32 * EXP_SCALE[(lb - 1) as usize];
                let b = if x >= 0.0 {
                    frac16(GAQ_B4_POS)
                } else {
                    frac16(GAQ_B4_NEG[idx])
                };
                x + frac16(GAQ_A4[idx]) * x + b
            } else {
                s as f32 * EXP_SCALE[(sb - 1) as usize] * 0.25
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Aht, BitReader, DecoderOptions, Policy, Rng, Substream};

    #[test]
    fn aht_zero_bit_bins_obey_the_block_dither_flag() {
        let mut substream = Substream::new();
        let mut options = DecoderOptions::default();
        substream.endmant[0] = 2;
        substream.bap[0][1] = 1;
        substream.aht[0] = Aht::Ready;
        substream.aht_coef[0][0][1] = 2.0;

        let mut noise = Rng::new(false);
        let mut bits = BitReader::new(&[0; crate::PAD]);
        substream.decode_aht(&mut bits, 0, 0, &mut noise, options);
        assert_eq!(substream.icoef[0][..2], [0, 2]);
        substream.dithflag[0] = true;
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
