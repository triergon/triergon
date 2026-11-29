//! Bit allocation side information (5.4.3) and the per-channel allocation run (7.2).

use super::{Aht, CPL, LFE, NCH, SnrOffsets, Substream};
use crate::bitalloc::{self, BaParams, BaRerun, CouplingLeak, MaskParams};
use crate::error::DecodeError;
use crate::header::StreamType;
use crate::tables::FASTGAIN;
use crate::trace::{BlockTrace, Trace};
use triergon_bitstream::BitReader;

/// Delta bit allocation mode (A/52 5.4.3.48).
#[derive(Clone, Copy)]
#[repr(u8)]
enum DeltaMode {
    Reuse,
    New,
    None,
    Reserved,
}

impl DeltaMode {
    fn read(br: &mut BitReader<'_>) -> Self {
        match br.read(2) {
            0 => Self::Reuse,
            1 => Self::New,
            2 => Self::None,
            _ => Self::Reserved,
        }
    }
}

impl Substream {
    /// Bit allocation parametric information, SNR offsets, fast gains and coupling leak.
    /// Returns the lowest bit-allocation stage that must be re-run for every channel.
    #[inline(always)]
    pub(super) fn parse_ba_info(
        &mut self,
        br: &mut BitReader<'_>,
        blk: usize,
        cplinu: bool,
        new_cpl_strategy: bool,
    ) -> Result<BaRerun, DecodeError> {
        let eac3 = self.is_eac3();
        let mut rerun_all = BaRerun::Nothing;
        if self
            .audio_frame
            .as_ref()
            .is_none_or(|frame| frame.allocation_params)
        {
            if br.bit() {
                self.allocation.params = BaParams {
                    sdcycod: br.read(2) as u8,
                    fdcycod: br.read(2) as u8,
                    sgaincod: br.read(2) as u8,
                    dbpbcod: br.read(2) as u8,
                    floorcod: br.read(3) as u8,
                };
                rerun_all = rerun_all.max(BaRerun::Mask);
            } else if blk == 0 && !eac3 {
                return Err(DecodeError::Invalid(
                    "bit allocation info missing in block 0",
                ));
            }
        } else {
            let def = BaParams {
                sdcycod: 2,
                fdcycod: 1,
                sgaincod: 1,
                dbpbcod: 2,
                floorcod: 7,
            };
            if self.allocation.params != def {
                self.allocation.params = def;
                rerun_all = rerun_all.max(BaRerun::Mask);
            }
        }
        rerun_all = self.parse_snr_offsets(br, blk, cplinu, rerun_all)?;
        if cplinu {
            let cplleake = if eac3 && self.firstcplleak {
                self.firstcplleak = false;
                true
            } else {
                br.bit()
            };
            if cplleake {
                self.allocation.coupling_leak = CouplingLeak {
                    fast: br.read(3) as u8,
                    slow: br.read(3) as u8,
                };
                self.ba_rerun[CPL] = self.ba_rerun[CPL].max(BaRerun::Mask);
            } else if !eac3 && new_cpl_strategy && blk == 0 {
                return Err(DecodeError::Invalid("coupling leak info missing"));
            }
        }
        Ok(rerun_all)
    }

    /// Per-channel signal-to-noise offsets and fast gain codes (5.4.3 and Annex E 2.3).
    // A common coupling-first iterator adds 1.907167% instructions on E-AC-3 5.1.
    #[inline(always)]
    fn parse_snr_offsets(
        &mut self,
        br: &mut BitReader<'_>,
        blk: usize,
        cplinu: bool,
        mut rerun_all: BaRerun,
    ) -> Result<BaRerun, DecodeError> {
        let nfch = self.nfchans;
        let eac3 = self.is_eac3();
        if !eac3 {
            if br.bit() {
                self.allocation.coarse_offset = br.read(6) as u8;
                if cplinu {
                    self.allocation.fine_offset[CPL] = br.read(4) as u8;
                    self.allocation.fast_gain[CPL] = br.read(3) as u8;
                }
                for ch in 0..nfch {
                    self.allocation.fine_offset[ch] = br.read(4) as u8;
                    self.allocation.fast_gain[ch] = br.read(3) as u8;
                }
                if self.lfeon {
                    self.allocation.fine_offset[LFE] = br.read(4) as u8;
                    self.allocation.fast_gain[LFE] = br.read(3) as u8;
                }
                rerun_all = rerun_all.max(BaRerun::Mask);
            } else if blk == 0 {
                return Err(DecodeError::Invalid("SNR offsets missing in block 0"));
            }
        } else {
            if self.snr_offsets == SnrOffsets::Frame {
                if blk == 0 || self.allocation.coarse_offset != self.frmcsnroffst {
                    rerun_all = rerun_all.max(BaRerun::Bap);
                }
                self.allocation.coarse_offset = self.frmcsnroffst;
                let f = self.frmfsnroffst;
                for v in &mut self.allocation.fine_offset {
                    if *v != f {
                        rerun_all = rerun_all.max(BaRerun::Bap);
                    }
                    *v = f;
                }
            } else {
                let snroffste = blk == 0 || br.bit();
                if snroffste {
                    self.allocation.coarse_offset = br.read(6) as u8;
                    if self.snr_offsets == SnrOffsets::Block {
                        let f = br.read(4) as u8;
                        self.allocation.fine_offset = [f; NCH];
                    } else {
                        if cplinu {
                            self.allocation.fine_offset[CPL] = br.read(4) as u8;
                        }
                        for ch in 0..nfch {
                            self.allocation.fine_offset[ch] = br.read(4) as u8;
                        }
                        if self.lfeon {
                            self.allocation.fine_offset[LFE] = br.read(4) as u8;
                        }
                    }
                    rerun_all = rerun_all.max(BaRerun::Bap);
                }
            }
            let fgaincode = self
                .audio_frame
                .as_ref()
                .is_some_and(|frame| frame.fast_gain)
                && br.bit();
            let mut new = [4u8; NCH];
            if fgaincode {
                if cplinu {
                    new[CPL] = br.read(3) as u8;
                }
                for v in new.iter_mut().take(nfch) {
                    *v = br.read(3) as u8;
                }
                if self.lfeon {
                    new[LFE] = br.read(3) as u8;
                }
            }
            for ch in 0..NCH {
                if self.allocation.fast_gain[ch] != new[ch] {
                    self.allocation.fast_gain[ch] = new[ch];
                    self.ba_rerun[ch] = self.ba_rerun[ch].max(BaRerun::Mask);
                }
            }
            if self.stream_type == StreamType::Independent && br.bit() {
                br.skip(10); // convsnroffst
            }
        }
        Ok(rerun_all)
    }

    /// Delta bit allocation; returns whether it was transmitted in this block.
    #[inline(always)]
    pub(super) fn parse_delta_ba(
        &mut self,
        br: &mut BitReader<'_>,
        blk: usize,
        cplinu: bool,
        trace: &mut Trace,
    ) -> Result<bool, DecodeError> {
        let nfch = self.nfchans;
        if let Some(t) = trace.cur() {
            if t.blocks.last().map(|b| b.blk) != Some(blk) {
                t.blocks.push(BlockTrace {
                    blk,
                    ..Default::default()
                });
            }
            if let Some(b) = t.blocks.last_mut() {
                b.dba_bit = br.position();
            }
        }
        let dbaie = self
            .audio_frame
            .as_ref()
            .is_none_or(|frame| frame.delta_allocation)
            && br.bit();
        if !dbaie {
            return Ok(false);
        }
        self.features.delta_ba = true;
        let mut mode = [DeltaMode::Reuse; NCH];
        if cplinu {
            mode[CPL] = DeltaMode::read(br);
        }
        for ch in 0..nfch {
            mode[ch] = DeltaMode::read(br);
        }
        // Delta allocation syntax codes the coupling channel first and omits LFE.
        for ch in cplinu.then_some(CPL).into_iter().chain(0..nfch) {
            match mode[ch] {
                DeltaMode::Reuse => {}
                DeltaMode::New => {
                    let d = &mut self.dba[ch];
                    d.active = true;
                    d.nseg = br.read(3) as usize;
                    for seg in 0..=d.nseg {
                        d.offst[seg] = br.read(5) as u8;
                        d.len[seg] = br.read(4) as u8;
                        d.ba[seg] = br.read(3) as u8;
                    }
                }
                DeltaMode::None => self.dba[ch].active = false,
                DeltaMode::Reserved => return Err(DecodeError::Invalid("reserved deltbae")),
            }
        }
        Ok(true)
    }

    pub(super) fn run_bit_allocation(&mut self, cplinu: bool) -> Result<(), DecodeError> {
        let all_zero_snr = self.allocation.coarse_offset == 0
            && self
                .channels(cplinu)
                .all(|ch| self.allocation.fine_offset[ch] == 0);
        for ch in self.channels(cplinu) {
            let level = self.ba_rerun[ch];
            if level == BaRerun::Nothing {
                continue;
            }
            self.ba_rerun[ch] = BaRerun::Nothing;
            // An AHT channel's allocation is fixed once its mantissas were read (block 0).
            if self.aht[ch] == Aht::Ready {
                continue;
            }
            let (start, end) = (self.strtmant[ch], self.endmant[ch]);
            if start >= end || end > 253 {
                // E.g. reused exponents that were never transmitted (corrupt stream).
                self.ba_rerun[ch] = BaRerun::Psd;
                return Err(DecodeError::Invalid("bit allocation range"));
            }
            if all_zero_snr {
                self.bap[ch][start..end].fill(0);
                // The cached stages are stale for the next block.
                self.ba_rerun[ch] = BaRerun::Psd;
                continue;
            }
            let cache = &mut self.ba_cache[ch];
            if level >= BaRerun::Psd {
                bitalloc::stage_psd(&self.exps[ch], start, end, cache);
            }
            if level >= BaRerun::Mask {
                let p = MaskParams {
                    start,
                    end,
                    fscod: self.hth_idx,
                    rate_shift: self.rate_shift,
                    params: self.allocation.params,
                    fgain: FASTGAIN[self.allocation.fast_gain[ch] as usize],
                    coupling_leak: self.allocation.coupling_leak,
                    dba: &self.dba[ch],
                };
                bitalloc::stage_mask(&p, cache)?;
            }
            let snroffset = ((((self.allocation.coarse_offset as i32) - 15) << 4)
                + self.allocation.fine_offset[ch] as i32)
                << 2;
            bitalloc::stage_bap(
                cache,
                start,
                end,
                snroffset,
                self.allocation.params.floorcod,
                self.aht[ch].enabled(),
                &mut self.bap[ch],
            );
        }
        Ok(())
    }
}
