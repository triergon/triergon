//! Coupling and spectral extension side information (5.4.3, Annex E 2.3.3).

use super::SpectralRange;
use super::Substream;
use crate::error::{DecodeError, Feature};
use crate::header::AudioCodingMode;
use crate::quant::EXP_SCALE;
use crate::tables::{DEF_CPL_BNDSTRC, spx_band_start};
use crate::trace::{BlockTrace, Trace};
use core::num::NonZeroUsize;
use triergon_bitstream::BitReader;

impl Substream {
    /// Coupling strategy flags; returns whether a new coupling strategy was read.
    #[inline(always)]
    pub(super) fn parse_cpl_use(
        &mut self,
        br: &mut BitReader<'_>,
        blk: usize,
        trace: &mut Trace,
    ) -> Result<bool, DecodeError> {
        let eac3 = self.is_eac3();
        let cplstre = if eac3 {
            self.coupling.new_strategy[blk]
        } else {
            br.bit()
        };
        let mut new_cpl_strategy = false;
        if cplstre {
            let cplinu = if eac3 {
                self.coupling.active_blocks[blk]
            } else {
                br.bit()
            };
            new_cpl_strategy = true;
            self.coupling.active = cplinu;
            if cplinu {
                if let Some(t) = trace.cur() {
                    t.ecplinu_bits.push(br.position());
                }
                self.parse_cpl_strategy(br)?;
            } else {
                self.coupling.channels = [false; 5];
                self.coupling.first_coordinates = [true; 5];
                self.coupling.first_leak = true;
                self.coupling.uses_phase_flags = false;
            }
        } else if !eac3 && blk == 0 {
            return Err(DecodeError::Invalid("coupling strategy missing in block 0"));
        }
        Ok(new_cpl_strategy)
    }

    /// Coupling coordinates and phase flags.
    #[inline(always)]
    pub(super) fn parse_cpl_coords(
        &mut self,
        br: &mut BitReader<'_>,
        blk: usize,
        new_cpl_strategy: bool,
        trace: &mut Trace,
    ) {
        let nfch = self.nfchans;
        let eac3 = self.is_eac3();
        let mode = self.audio_coding_mode;
        let mut cplcoe0 = [false; 2];
        for ch in 0..nfch {
            if self.coupling.channels[ch] {
                let cplcoe = if eac3 && self.coupling.first_coordinates[ch] {
                    self.coupling.first_coordinates[ch] = false;
                    true
                } else {
                    br.bit()
                };
                if cplcoe {
                    if ch < 2 {
                        cplcoe0[ch] = true;
                    }
                    let mstrcplco = br.read(2);
                    for bnd in 0..self.coupling.bands {
                        let e = br.read(4);
                        let m = br.read(4) as i32;
                        // 7.4.3: mantissa m/16 (e = 15) or (m + 16)/32, scaled by
                        // 2^-(e + 3 * mstrcplco); in Q29 the shift is at most 24.
                        let mant = if e == 15 { 2 * m } else { m + 16 };
                        self.coupling.coordinates[ch][bnd] = mant << (24 - (e + 3 * mstrcplco));
                    }
                }
            } else if eac3 {
                self.coupling.first_coordinates[ch] = true;
            }
        }
        if let Some(t) = trace.cur() {
            t.blocks.push(BlockTrace {
                blk,
                cplstre: new_cpl_strategy,
                #[cfg(feature = "reference-trace")]
                phsflginu_bit: self.coupling.phase_flags_in_use_bit,
                #[cfg(not(feature = "reference-trace"))]
                phsflginu_bit: None,
                phsflg_bit: br.position(),
                ncplbnd: self.coupling.bands,
                cplcoe_any: cplcoe0[0] || cplcoe0[1],
                dba_bit: 0,
            });
        }
        if mode == AudioCodingMode::Stereo
            && self.coupling.uses_phase_flags
            && (cplcoe0[0] || cplcoe0[1])
        {
            for bnd in 0..self.coupling.bands {
                self.coupling.phase_flags[bnd] = br.bit();
            }
            self.features.phase_flags = true;
        }
    }

    pub(super) fn parse_spx_strategy(&mut self, br: &mut BitReader<'_>) -> Result<(), DecodeError> {
        if !br.bit() {
            self.spectral.range = None;
            self.spectral.channels = [false; 5];
            self.spectral.first_coordinates = [true; 5];
            return Ok(());
        }
        self.features.spx = true;
        if self.audio_coding_mode == AudioCodingMode::Mono {
            self.spectral.channels[0] = true;
        } else {
            for ch in 0..self.nfchans {
                self.spectral.channels[ch] = br.bit();
            }
        }
        let copy_start = br.read(2) as usize;
        let begin_code = br.read(3) as usize;
        let end_code = br.read(3) as usize;
        let begin = if begin_code < 6 {
            begin_code + 2
        } else {
            2 * begin_code - 3
        };
        let end = if end_code < 3 {
            end_code + 5
        } else {
            2 * end_code + 3
        };
        if begin >= end {
            return Err(DecodeError::Invalid("spx begin >= end"));
        }
        if copy_start >= begin {
            return Err(DecodeError::Invalid("spx copy start >= begin"));
        }
        self.spectral.range = NonZeroUsize::new(begin).map(|start| SpectralRange {
            start,
            end,
            copy_start,
        });
        if br.bit() {
            for bnd in begin + 1..end {
                self.spectral.band_structure[bnd] = br.bit();
            }
        }
        // Band sizes (Annex E 3.6.2).
        self.spectral.bands = 1;
        self.spectral.band_lengths[0] = 12;
        for bnd in begin + 1..end {
            if !self.spectral.band_structure[bnd] {
                self.spectral.band_lengths[self.spectral.bands] = 12;
                self.spectral.bands += 1;
            } else {
                self.spectral.band_lengths[self.spectral.bands - 1] += 12;
            }
        }
        Ok(())
    }

    pub(super) fn parse_spx_coords(
        &mut self,
        br: &mut BitReader<'_>,
        range: SpectralRange,
        compatible_noise: bool,
    ) {
        for ch in 0..self.nfchans {
            if !self.spectral.channels[ch] {
                self.spectral.first_coordinates[ch] = true;
                continue;
            }
            let spxcoe = if self.spectral.first_coordinates[ch] {
                self.spectral.first_coordinates[ch] = false;
                true
            } else {
                br.bit()
            };
            if !spxcoe {
                continue;
            }
            let spxblnd = br.read(5) as f32;
            let mstrspxco = br.read(2) as usize;
            let noffset = spxblnd / 32.0;
            let spx_end_mant = spx_band_start(range.end) as f32;
            let mut spxmant = spx_band_start(range.start.get());
            for bnd in 0..self.spectral.bands {
                let e = br.read(4) as usize;
                let m = br.read(2) as f32;
                let t = if e == 15 { m / 4.0 } else { (m + 4.0) / 8.0 };
                self.spectral.coordinates[ch][bnd] = t * EXP_SCALE[(e + 3 * mstrspxco).min(31)];
                // Annex E 3.6.4.2.1 blending factors.
                let bandsize = self.spectral.band_lengths[bnd];
                let mut nratio = (spxmant as f32 + 0.5 * bandsize as f32) / spx_end_mant - noffset;
                nratio = nratio.clamp(0.0, 1.0);
                self.spectral.noise_blend[ch][bnd] = if compatible_noise {
                    (3.0 * nratio).sqrt()
                } else {
                    nratio.sqrt()
                };
                self.spectral.signal_blend[ch][bnd] = (1.0 - nratio).sqrt();
                spxmant += bandsize;
            }
        }
    }

    fn parse_cpl_strategy(&mut self, br: &mut BitReader<'_>) -> Result<(), DecodeError> {
        let eac3 = self.is_eac3();
        if eac3 && br.bit() {
            self.features.ecpl = true;
            return Err(DecodeError::Unsupported(Feature::EnhancedCoupling));
        }
        if eac3 && self.audio_coding_mode == AudioCodingMode::Stereo {
            self.coupling.channels[0] = true;
            self.coupling.channels[1] = true;
        } else {
            for ch in 0..self.nfchans {
                self.coupling.channels[ch] = br.bit();
            }
        }
        for ch in self.nfchans..5 {
            self.coupling.channels[ch] = false;
        }
        let stereo = self.audio_coding_mode == AudioCodingMode::Stereo;
        #[cfg(feature = "reference-trace")]
        {
            self.coupling.phase_flags_in_use_bit = stereo.then(|| br.position());
        }
        self.coupling.uses_phase_flags = stereo && br.bit();
        self.coupling.begin_code = br.read(4) as i32;
        let end_code = if eac3 && let Some(range) = self.spectral.range {
            range.start.get() as i32 - 4
        } else {
            br.read(4) as i32
        };
        let ncplsubnd = 3 + end_code - self.coupling.begin_code;
        if ncplsubnd < 1 {
            return Err(DecodeError::Invalid("coupling end before begin"));
        }
        let ncplsubnd = ncplsubnd as usize;
        let begf = self.coupling.begin_code as usize;
        if begf + ncplsubnd > 18 {
            return Err(DecodeError::Invalid("coupling range"));
        }
        self.coupling.subbands = ncplsubnd;
        let read_strc = if eac3 { br.bit() } else { true };
        if read_strc {
            for bnd in 1..ncplsubnd {
                self.coupling.band_structure[begf + bnd] = br.bit();
            }
            self.coupling.band_structure_set = true;
        } else if !self.coupling.band_structure_set {
            self.coupling.band_structure = DEF_CPL_BNDSTRC;
            self.coupling.band_structure_set = true;
        }
        let mut nb = 0usize;
        for sb in 0..ncplsubnd {
            if sb > 0 && !self.coupling.band_structure[begf + sb] {
                nb += 1;
            }
            self.coupling.band_of_subband[sb] = nb as u8;
        }
        self.coupling.bands = nb + 1;
        self.coupling.start = begf * 12 + 37;
        self.coupling.end = ((end_code + 3) * 12 + 37) as usize;
        Ok(())
    }
}
