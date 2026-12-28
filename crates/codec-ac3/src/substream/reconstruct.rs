//! Coefficient reconstruction (decoupling, rematrixing, spectral extension, dynamic
//! range) and the inverse transform with overlap-add (7.4-7.9).

use super::SpectralRange;
use super::{BlockSink, CPL, LFE, NCH, NoiseMode, Substream};
use crate::header::AudioCodingMode;
use crate::imdct::Imdct;
use crate::noise::Rng;
use crate::tables::{REMAT_BANDS, SPX_ATTENUATION, spx_band_start};

impl Substream {
    pub(super) fn reconstruct(&mut self, rng: &mut Rng, noise: NoiseMode) {
        let nfch = self.nfchans;
        // The mantissas of this block fill bins 0..endmant, decoupling fills the coupling
        // range; only the bins below the higher of the two are converted.
        let mut top = [0; NCH];
        for ch in 0..nfch {
            let end = self.end_bin[ch];
            top[ch] = if self.coupling.active && self.coupling.channels[ch] {
                let (lo, hi) = (self.coupling.start, self.coupling.end);
                if end < lo {
                    self.icoef[ch][end..lo].fill(0);
                }
                end.max(hi)
            } else {
                end
            };
        }
        top[LFE] = 7;
        if self.coupling.active {
            if rng.compatible() {
                self.decouple::<true>(rng, noise);
            } else {
                self.decouple::<false>(rng, noise);
            }
        }
        // Rematrixing (7.5.4), limited to the lower bandwidth of the two channels.
        if self.audio_coding_mode == AudioCodingMode::Stereo && self.rematrix.bands > 0 {
            let upper = self.end_bin[0].min(self.end_bin[1]);
            let (l, r) = self.icoef.split_at_mut(1);
            let (l, r) = (&mut l[0], &mut r[0]);
            for b in 0..self.rematrix.bands {
                if !self.rematrix.flags[b] {
                    continue;
                }
                let lo = REMAT_BANDS[b];
                let hi = REMAT_BANDS[b + 1].min(upper);
                for bin in lo..hi {
                    let (a, c) = (l[bin], r[bin]);
                    l[bin] = a + c;
                    r[bin] = a - c;
                }
            }
        }
        // Conversion to float with the dynamic range gain (7.7.1) of each channel.
        let g0 = self.dynamic_range[0] * Q23_SCALE;
        let g1 = if self.audio_coding_mode == AudioCodingMode::DualMono {
            self.dynamic_range[1] * Q23_SCALE
        } else {
            g0
        };
        for ch in self.channels(false) {
            let g = if ch == 1 { g1 } else { g0 };
            let n = top[ch];
            for (d, &s) in self.coef[ch][..n].iter_mut().zip(&self.icoef[ch][..n]) {
                *d = s as f32 * g;
            }
            if self.coef_end[ch] > n {
                self.coef[ch][n..self.coef_end[ch]].fill(0.0);
            }
            self.coef_end[ch] = n;
        }
        // Spectral extension (Annex E 3.6).
        if self.is_eac3()
            && let Some(range) = self.spectral.range
        {
            for ch in 0..nfch {
                if self.spectral.channels[ch] {
                    let end = self.apply_spx(ch, range, rng, noise);
                    self.coef_end[ch] = self.coef_end[ch].max(end);
                }
            }
        }
    }

    /// Reconstructs the coupling bands (7.4.3) and dithers unallocated bins (7.3.4).
    #[inline(always)]
    fn decouple<const REFERENCE: bool>(&mut self, rng: &mut Rng, noise: NoiseMode) {
        let begin = self.coupling.begin_code as usize * 12 + 37;
        for ch in 0..self.nfchans {
            if !self.coupling.channels[ch] {
                continue;
            }
            let dither = self.dither_flags[ch] && (REFERENCE || noise == NoiseMode::Normal);
            if dither {
                self.decouple_channel::<REFERENCE, true>(ch, begin, rng);
            } else {
                self.decouple_channel::<REFERENCE, false>(ch, begin, rng);
            }
        }
    }

    // Keep the per-channel coupling loop outside the block decoder's register set.
    #[inline(never)]
    fn decouple_channel<const REFERENCE: bool, const DITHER: bool>(
        &mut self,
        ch: usize,
        begin: usize,
        rng: &mut Rng,
    ) {
        let phase = ch == 1
            && self.audio_coding_mode == AudioCodingMode::Stereo
            && self.coupling.uses_phase_flags;
        for sb in 0..self.coupling.subbands {
            let band = usize::from(self.coupling.band_of_subband[sb]);
            let coordinate = i64::from(self.coupling.coordinates[ch][band]);
            let flip = phase && self.coupling.phase_flags[band];
            let first = begin + sb * 12;
            for bin in first..first + 12 {
                self.icoef[ch][bin] = if !(REFERENCE && DITHER) && self.bap[CPL][bin] == 0 {
                    if DITHER {
                        rng.dither_q23() >> self.exponents[CPL][bin]
                    } else {
                        0
                    }
                } else {
                    let v = saturate((i64::from(self.icoef[CPL][bin]) * coordinate) >> 26);
                    if flip { -v } else { v }
                };
            }
        }
    }

    /// Returns the end of the extended bins.
    fn apply_spx(
        &mut self,
        ch: usize,
        range: SpectralRange,
        rng: &mut Rng,
        noise: NoiseMode,
    ) -> usize {
        let tc = &mut self.coef[ch];
        let copystart = spx_band_start(range.copy_start);
        let copyend = spx_band_start(range.start.get());
        let mut copy = copystart;
        let mut insert = copyend;
        let mut wrap = [false; 18];
        let mut rms = [0.0; 18];
        for bnd in 0..self.spectral.bands {
            let bandsize = self.spectral.band_lengths[bnd];
            if copy + bandsize > copyend {
                copy = copystart;
                wrap[bnd] = true;
            }
            let mut energy = 0.0;
            for _ in 0..bandsize {
                if copy == copyend {
                    copy = copystart;
                }
                let coefficient = tc[copy];
                tc[insert] = coefficient;
                energy += coefficient * coefficient;
                insert += 1;
                copy += 1;
            }
            rms[bnd] = (energy / bandsize as f32).sqrt();
        }
        // Band border notch filter.
        if self.spectral.attenuated[ch] {
            let code = self.spectral.attenuation_codes[ch] as usize;
            let att = SPX_ATTENUATION[code];
            let notch = |tc: &mut [f32; 256], border: usize| {
                tc[border - 2] *= att[0];
                tc[border - 1] *= att[1];
                tc[border] *= att[2];
                tc[border + 1] *= att[1];
                tc[border + 2] *= att[0];
            };
            notch(tc, copyend);
            let mut border = copyend + self.spectral.band_lengths[0];
            for bnd in 1..self.spectral.bands {
                if wrap[bnd] {
                    notch(tc, border);
                }
                border += self.spectral.band_lengths[bnd];
            }
            self.features.spx_atten = true;
        }
        // Noise blending and coordinate scaling.
        let mut m = copyend;
        for bnd in 0..self.spectral.bands {
            let bs = self.spectral.band_lengths[bnd];
            let co = self.spectral.coordinates[ch][bnd] * 32.0;
            let band = &mut tc[m..m + bs];
            if rng.compatible() {
                let signal = self.spectral.signal_blend[ch][bnd] * co;
                let amplitude = (self.spectral.noise_blend[ch][bnd] * co) * rms[bnd];
                for v in band {
                    *v = *v * signal + rng.compatible_spx_noise(amplitude);
                }
            } else {
                let nscale = rms[bnd] * self.spectral.noise_blend[ch][bnd];
                let sscale = self.spectral.signal_blend[ch][bnd];
                for v in band {
                    let n = if noise == NoiseMode::Normal {
                        rng.uniform() * SQRT3
                    } else {
                        0.0
                    };
                    *v = (*v * sscale + n * nscale) * co;
                }
            }
            m += bs;
        }
        m
    }

    /// Remaps the overlap delay lines before the first block that mixes transform
    /// lengths, as if a previous downmix needed to be expanded to the coded channels.
    pub(super) fn remap_mixed_transform_overlap(&mut self) {
        let d = &mut self.delay;
        match self.audio_coding_mode {
            AudioCodingMode::DualMono | AudioCodingMode::Stereo => d[1] = d[0],
            AudioCodingMode::StereoMonoSurround => d[2].fill(0.0),
            AudioCodingMode::StereoSurroundPair => {
                d[3].fill(0.0);
                d[2].fill(0.0);
            }
            AudioCodingMode::ThreeFront
            | AudioCodingMode::ThreeFrontMonoSurround
            | AudioCodingMode::ThreeFrontSurroundPair => {
                if self.audio_coding_mode == AudioCodingMode::ThreeFrontSurroundPair {
                    d[4].fill(0.0);
                }
                if self.audio_coding_mode.has_surround() {
                    d[3].fill(0.0);
                }
                d[2] = d[1];
                d[1].fill(0.0);
            }
            AudioCodingMode::Mono => {}
        }
    }

    pub(super) fn synthesize(&mut self, blk: usize, imdct: &mut Imdct, sink: &mut BlockSink<'_>) {
        for ch in self.channels(false) {
            let short = ch != LFE && self.block_switch[ch];
            let out = sink.block(ch, blk);
            if short {
                imdct.short(&self.coef[ch], &mut self.delay[ch], out);
            } else {
                imdct.long(&self.coef[ch], &mut self.delay[ch], out);
            }
        }
    }
}

/// `x` clamped to the `i32` range.
#[inline]
fn saturate(x: i64) -> i32 {
    x.clamp(i32::MIN.into(), i32::MAX.into()) as i32
}

/// 2^-23: scale of the Q23 coefficient integers.
const Q23_SCALE: f32 = 1.0 / 8388608.0;
const SQRT3: f32 = 1.732_050_8;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dither_for_uncoded_coupled_bins_uses_each_channel_flag() {
        let mut stream = Substream::new();
        stream.nfchans = 2;
        stream.coupling.channels[..2].fill(true);
        stream.dither_flags[0] = true;
        stream.coupling.subbands = 1;
        stream.icoef[CPL][37] = 400;
        let mut rng = Rng::new(false);
        let first_dither = Rng::new(false).dither_q23();
        stream.decouple::<false>(&mut rng, NoiseMode::Normal);
        assert_eq!(stream.icoef[0][37], first_dither);
        assert_ne!(first_dither, 0);
        assert_eq!(stream.icoef[1][37], 0);
        stream.decouple::<false>(&mut rng, NoiseMode::Off);
        assert_eq!(stream.icoef[0][37], 0);
        stream.coupling.coordinates[0][0] = 1 << 26;
        stream.decouple::<true>(&mut Rng::new(true), NoiseMode::Normal);
        assert_eq!(stream.icoef[0][37], 400);
        assert_eq!(stream.icoef[1][37], 0);
    }
}
