//! Output stages: filter bank setup and history, output plane layout, subband-domain
//! post-processing (X96 recombination, XCh down-mix removal, sum/difference), QMF
//! synthesis and LFE interpolation.

use super::{CoreFrame, FrameDecoder, MAX_SLOTS, X96Bank};
use crate::header::{ArrangementMode, LfeInterpolation};
use crate::qmf::{Qmf, QmfState};
use crate::subframe::{HIST, SubBuf};
use crate::{AudioFrame, ChannelLayout, DecodeError, Speaker};
use triergon_codec::Error;

impl FrameDecoder {
    /// Allocates the 64-band filter bank on first use and sizes the synthesis scratch,
    /// then resets filter bank histories on an output rate change and saves the subband
    /// histories for the next frame. Storage is sized before any history changes.
    #[inline(always)]
    pub(super) fn prepare_synthesis(
        &mut self,
        f: &CoreFrame<'_>,
        nslots: usize,
        have_x96: bool,
    ) -> Result<(), Error> {
        let blocks = f.h.blocks;
        if have_x96 && self.x96.is_none() {
            self.x96 = Some(X96Bank::new(&self.budget)?);
        }
        let bands = if have_x96 { 64 } else { 32 };
        if self.tbuf.len() < blocks * bands {
            self.tbuf.try_resize(blocks * bands, 0.0)?;
        }
        let n48 = blocks * 32;
        if have_x96 && f.h.lfe_mode != LfeInterpolation::Off && self.lfe48.len() < n48 {
            self.lfe48.try_resize(n48, 0.0)?;
        }

        if have_x96 != self.prev_x96 {
            // Output rate changes: filter bank histories do not carry over.
            for q in &mut self.qstate {
                q.reset();
            }
            if let Some(bank) = &mut self.x96 {
                bank.reset();
            }
            self.lfe2x.reset();
        }
        self.prev_x96 = have_x96;

        // Histories for the next frame are taken before any in-place post-processing.
        self.sub.save_history(0..nslots, blocks);
        if have_x96 && let Some(xb) = self.x96buf.as_mut() {
            xb.save_history(0..f.set.nch, blocks);
        }
        Ok(())
    }

    /// Subband-domain post-processing, in place on the synthesis source rows.
    #[inline(always)]
    pub(super) fn postprocess_subbands(
        &mut self,
        f: &CoreFrame<'_>,
        xch: bool,
        have_x96: bool,
    ) -> Result<(), DecodeError> {
        let (h, set) = (&f.h, &f.set);
        let blocks = h.blocks;
        if have_x96 {
            // X96 recombination: core subband samples join the residual's lower 32 bands
            // (no saturation, observed `x96_s58` / `x96_s60`).
            let xbuf = self
                .x96buf
                .as_mut()
                .ok_or(DecodeError::Invalid("X96 buffer"))?;
            for ch in 0..set.nch {
                for b in 0..32 {
                    let core_row = self.sub.row(ch, b);
                    let row = xbuf.row_mut(ch, b);
                    for t in HIST..HIST + blocks {
                        row[t] += core_row[t];
                    }
                }
            }
        }
        if xch && let Some((l, r)) = surround_pair(h.audio_mode) {
            // XCh carries Cs; the core surrounds hold Ls + 0.7071 Cs and
            // Rs + 0.7071 Cs (clause 6.4.1). Remove the embedded down-mix.
            for b in 0..32 {
                for pair_ch in [l, r] {
                    let (row, cs): (&mut [f32], &[f32]) = match self.x96buf.as_mut() {
                        Some(xb) if have_x96 => (xb.row_mut(pair_ch, b), self.sub.row(set.nch, b)),
                        _ => {
                            let (row, cs) = self.sub.row_pair_mut(pair_ch, set.nch, b);
                            (row, cs)
                        }
                    };
                    for (v, &c) in row[HIST..HIST + blocks]
                        .iter_mut()
                        .zip(&cs[HIST..HIST + blocks])
                    {
                        *v -= c * core::f32::consts::FRAC_1_SQRT_2;
                    }
                }
            }
        }
        let (src, sbands): (&mut SubBuf, usize) = match self.x96buf.as_mut() {
            Some(xb) if have_x96 => (xb, 64),
            _ => (&mut self.sub, 32),
        };
        let fpair = if h.front_sum_difference || h.audio_mode == ArrangementMode::SumDifference {
            front_pair(h.audio_mode)
        } else {
            None
        };
        let spair = if h.surround_sum_difference {
            surround_pair(h.audio_mode)
        } else {
            None
        };
        for (l, r) in [fpair, spair].into_iter().flatten() {
            for b in 0..sbands {
                let (ll, rr) = src.row_pair_mut(l, r, b);
                for (a, c) in ll[HIST..HIST + blocks]
                    .iter_mut()
                    .zip(&mut rr[HIST..HIST + blocks])
                {
                    (*a, *c) = (*a + *c, *a - *c);
                }
            }
        }
        Ok(())
    }

    /// Synthesis: transpose each slot to time-major blocks and run the filter bank
    /// straight into its output plane.
    #[inline(always)]
    pub(super) fn synthesize(
        &mut self,
        out: &mut AudioFrame,
        f: &CoreFrame<'_>,
        nslots: usize,
        have_x96: bool,
        plane_of: &[usize; MAX_SLOTS],
    ) -> Result<(), DecodeError> {
        let h = &f.h;
        let bands = if have_x96 { 64 } else { 32 };
        let blocks = h.blocks;
        let mut x96 = if have_x96 {
            let bank = self.x96.as_deref_mut();
            Some(bank.ok_or(DecodeError::Invalid("X96 filter bank"))?)
        } else {
            None
        };
        let qmf = if h.perfect_reconstruction {
            &self.qmf_pr
        } else {
            &self.qmf_np
        };
        for ch in 0..nslots {
            let (srcbuf, sb): (&SubBuf, usize) = match self.x96buf.as_ref() {
                Some(xb) if have_x96 && ch < f.set.nch => (xb, 64),
                _ => (&self.sub, 32),
            };
            let tb = &mut self.tbuf[..blocks * bands];
            if sb < bands {
                tb.fill(0.0);
            }
            for b in 0..sb {
                let row = &srcbuf.row(ch, b)[HIST..HIST + blocks];
                for (t, &v) in row.iter().enumerate() {
                    tb[t * bands + b] = v;
                }
            }
            let plane = &mut out.planes[plane_of[ch]];
            match &mut x96 {
                Some(bank) => run_bank(&bank.qmf, &mut bank.state[ch], tb, plane, blocks),
                None => run_bank(qmf, &mut self.qstate[ch], tb, plane, blocks),
            }
        }
        Ok(())
    }

    /// LFE interpolation into output plane `lp` (with the 2x stage at the X96 rate).
    #[inline(always)]
    pub(super) fn synthesize_lfe(
        &mut self,
        out: &mut AudioFrame,
        lp: usize,
        f: &CoreFrame<'_>,
        have_x96: bool,
    ) {
        let h = &f.h;
        let blocks = h.blocks;
        let nsamples = blocks * if have_x96 { 64 } else { 32 };
        let factor = if h.lfe_mode == LfeInterpolation::By128 {
            128
        } else {
            64
        };
        let n48 = blocks * 32;
        let ndec = n48 / factor;
        let plane = &mut out.planes[lp];
        if have_x96 {
            self.lfe_state.interpolate(
                &self.lfe_fir,
                factor,
                &self.lfe_dec[..ndec],
                &mut self.lfe48[..n48],
                self.policy,
            );
            self.lfe2x
                .interpolate(&self.lfe48[..n48], &mut plane[..nsamples], self.policy);
        } else {
            self.lfe_state.interpolate(
                &self.lfe_fir,
                factor,
                &self.lfe_dec[..ndec],
                &mut plane[..nsamples],
                self.policy,
            );
        }
    }

    /// Output plane order (FFmpeg native order) and output format, the frame's storage
    /// charged first. Returns the plane of every coded slot and the LFE plane.
    #[inline(always)]
    pub(super) fn output_layout(
        &mut self,
        out: &mut AudioFrame,
        f: &CoreFrame<'_>,
        xch: bool,
        have_x96: bool,
    ) -> Result<([usize; MAX_SLOTS], Option<usize>), DecodeError> {
        let (h, set) = (&f.h, &f.set);
        let nsamples = h.blocks * if have_x96 { 64 } else { 32 };
        let mut order = [(Speaker::FrontLeft, None); MAX_SLOTS + 1];
        let mut n = 0;
        for (ch, &sp) in f.speakers.iter().enumerate() {
            order[n] = (sp, Some(ch as u8));
            n += 1;
        }
        if xch {
            order[n] = (Speaker::BackCenter, Some(set.nch as u8));
            n += 1;
        }
        if h.lfe_mode != LfeInterpolation::Off {
            order[n] = (Speaker::LowFrequency, None);
            n += 1;
        }
        let order = &mut order[..n];
        order.sort_by_key(|e| e.0);
        let mut plane_of = [0usize; MAX_SLOTS];
        let mut lfe_plane = None;
        out.try_resize(n, nsamples, &mut self.output_charge)?;
        out.sample_rate = if have_x96 {
            h.sample_rate * 2
        } else {
            h.sample_rate
        };
        out.samples_per_channel = nsamples;
        out.layout = ChannelLayout::new(order.iter().map(|e| e.0))
            .ok_or(DecodeError::Invalid("more than 16 output planes"))?;
        for (i, &(_, src)) in order.iter().enumerate() {
            if let Some(channel) = src {
                plane_of[usize::from(channel)] = i;
            } else {
                lfe_plane = Some(i);
            }
        }
        Ok((plane_of, lfe_plane))
    }
}

/// Run `qmf` over `blocks` time-major blocks of `tb` into `plane`.
#[inline(always)]
fn run_bank<const TAPS: usize, const LEN: usize>(
    qmf: &Qmf<TAPS>,
    st: &mut QmfState<LEN>,
    tb: &[f32],
    plane: &mut [f32],
    blocks: usize,
) {
    let bands = TAPS / 16;
    for t in 0..blocks {
        qmf.synth(
            st,
            &tb[t * bands..t * bands + bands],
            &mut plane[t * bands..t * bands + bands],
        );
    }
}

/// Coded slot indices of the front and surround L/R pairs for sum/difference decoding.
fn front_pair(audio_mode: ArrangementMode) -> Option<(usize, usize)> {
    use ArrangementMode::{
        Stereo, StereoBackCenter, StereoSurroundPair, SumDifference, ThreeFront,
        ThreeFrontBackCenter, ThreeFrontSurroundPair, TotalStereo,
    };
    match audio_mode {
        Stereo | SumDifference | TotalStereo | StereoBackCenter | StereoSurroundPair => {
            Some((0, 1))
        }
        ThreeFront | ThreeFrontBackCenter | ThreeFrontSurroundPair => Some((1, 2)),
        _ => None,
    }
}

fn surround_pair(audio_mode: ArrangementMode) -> Option<(usize, usize)> {
    use ArrangementMode::{StereoSurroundPair, ThreeFrontSurroundPair};
    match audio_mode {
        StereoSurroundPair => Some((2, 3)),
        ThreeFrontSurroundPair => Some((3, 4)),
        _ => None,
    }
}
