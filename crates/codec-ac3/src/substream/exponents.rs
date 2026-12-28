//! Exponent strategies, channel bandwidths and grouped exponents (5.4.3, 7.1).

use super::{CPL, LFE, Substream};
use crate::bitalloc::BaRerun;
use crate::error::DecodeError;
use crate::tables::spx_band_start;
use triergon_bitstream::BitReader;

impl Substream {
    /// Exponent strategies (AC-3 carries them per block) and channel bandwidth codes.
    #[inline(always)]
    pub(super) fn parse_exp_strategies(
        &mut self,
        br: &mut BitReader<'_>,
        blk: usize,
        cplinu: bool,
    ) -> Result<(), DecodeError> {
        let nfch = self.nfchans;
        let eac3 = self.is_eac3();
        if !eac3 {
            self.exponent_strategies[CPL][blk] = if cplinu {
                ExpStrategy::from_code(br.read(2))
            } else {
                ExpStrategy::Reuse
            };
            for ch in 0..nfch {
                self.exponent_strategies[ch][blk] = ExpStrategy::from_code(br.read(2));
            }
            if self.lfeon {
                self.exponent_strategies[LFE][blk] = ExpStrategy::from_code(br.read(1));
            }
        }
        if blk == 0
            && !eac3
            && self
                .channels(false)
                .any(|ch| self.exponent_strategies[ch][0] == ExpStrategy::Reuse)
        {
            return Err(DecodeError::Invalid("exponent reuse in block 0"));
        }
        // Channel bandwidth codes.
        for ch in 0..nfch {
            if self.exponent_strategies[ch][blk] != ExpStrategy::Reuse {
                if self.coupling.channels[ch] && cplinu {
                    self.end_bin[ch] = self.coupling.start;
                } else if eac3
                    && self.spectral.channels[ch]
                    && let Some(range) = self.spectral.range
                {
                    self.end_bin[ch] = spx_band_start(range.start.get());
                } else {
                    let chbwcod = br.read(6) as usize;
                    if chbwcod > 60 {
                        return Err(DecodeError::Invalid("chbwcod > 60"));
                    }
                    self.end_bin[ch] = (chbwcod + 12) * 3 + 37;
                }
                self.start_bin[ch] = 0;
            }
        }
        Ok(())
    }

    /// Coupling, full-bandwidth and LFE exponents.
    #[inline(always)]
    pub(super) fn parse_exponents(
        &mut self,
        br: &mut BitReader<'_>,
        blk: usize,
        cplinu: bool,
        new_cpl_strategy: bool,
    ) -> Result<(), DecodeError> {
        let nfch = self.nfchans;
        let eac3 = self.is_eac3();
        if cplinu && self.exponent_strategies[CPL][blk] != ExpStrategy::Reuse {
            let cplabsexp = (br.read(4) as u8) << 1;
            let gs = self.exponent_strategies[CPL][blk].group_size();
            let ngrps = (self.coupling.end - self.coupling.start) / (3 * gs);
            let start = self.coupling.start;
            decode_exponents(br, &mut self.exponents[CPL], cplabsexp, start, ngrps, gs)?;
            self.start_bin[CPL] = self.coupling.start;
            self.end_bin[CPL] = self.coupling.end;
            self.ba_rerun[CPL] = BaRerun::Psd;
        } else if cplinu
            && new_cpl_strategy
            && !eac3
            && self.exponent_strategies[CPL][blk] == ExpStrategy::Reuse
            && blk == 0
        {
            return Err(DecodeError::Invalid("coupling exponents missing"));
        }
        for ch in 0..nfch {
            let strategy = self.exponent_strategies[ch][blk];
            if strategy != ExpStrategy::Reuse {
                let absexp = br.read(4) as u8;
                let gs = strategy.group_size();
                let end = self.end_bin[ch];
                let ngrps = (end - 1 + 3 * gs - 3) / (3 * gs);
                self.exponents[ch][0] = absexp;
                decode_exponents(br, &mut self.exponents[ch], absexp, 1, ngrps, gs)?;
                br.skip(2); // gainrng
                self.ba_rerun[ch] = BaRerun::Psd;
            }
        }
        if self.lfeon && self.exponent_strategies[LFE][blk] != ExpStrategy::Reuse {
            let absexp = br.read(4) as u8;
            self.exponents[LFE][0] = absexp;
            decode_exponents(br, &mut self.exponents[LFE], absexp, 1, 2, 1)?;
            self.start_bin[LFE] = 0;
            self.end_bin[LFE] = 7;
            self.ba_rerun[LFE] = BaRerun::Psd;
        }
        Ok(())
    }
}

/// Exponent strategy of one channel in one block (5.4.3.21-23, Table 5.16).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExpStrategy {
    /// Reuse the previous block's exponents.
    Reuse = 0,
    /// One exponent per transform coefficient.
    D15 = 1,
    /// One exponent per two coefficients.
    D25 = 2,
    /// One exponent per four coefficients.
    D45 = 3,
}

impl ExpStrategy {
    /// The strategy of a chexpstr/cplexpstr code (2 bits) or lfeexpstr (1 bit).
    #[inline(always)]
    pub(crate) fn from_code(code: u32) -> Self {
        match code & 3 {
            0 => ExpStrategy::Reuse,
            1 => ExpStrategy::D15,
            2 => ExpStrategy::D25,
            _ => ExpStrategy::D45,
        }
    }

    /// Coefficients sharing one exponent (7.1.3).
    #[inline]
    fn group_size(self) -> usize {
        match self {
            ExpStrategy::D15 => 1,
            ExpStrategy::D25 => 2,
            _ => 4,
        }
    }
}

/// Decodes grouped differential exponents (7.1.3) into `exps[first..]`.
fn decode_exponents(
    br: &mut BitReader<'_>,
    exps: &mut [u8; 256],
    absexp: u8,
    first: usize,
    ngrps: usize,
    gs: usize,
) -> Result<(), DecodeError> {
    let mut prev = absexp as i32;
    let mut pos = first;
    if pos + ngrps * 3 * gs > 256 {
        return Err(DecodeError::Invalid("exponent range"));
    }
    for _ in 0..ngrps {
        let gexp = br.read(7) as usize;
        if gexp > 124 {
            return Err(DecodeError::Invalid("grouped exponent > 124"));
        }
        let d = [gexp / 25, (gexp % 25) / 5, gexp % 5];
        for &m in &d {
            prev += m as i32 - 2;
            if !(0..=24).contains(&prev) {
                return Err(DecodeError::Invalid("exponent out of range"));
            }
            let v = prev as u8;
            match gs {
                1 => exps[pos] = v,
                2 => {
                    exps[pos] = v;
                    exps[pos + 1] = v;
                }
                _ => {
                    exps[pos] = v;
                    exps[pos + 1] = v;
                    exps[pos + 2] = v;
                    exps[pos + 3] = v;
                }
            }
            pos += gs;
        }
    }
    Ok(())
}
