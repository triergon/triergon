//! Output stages: filter bank setup and history, output plane layout, subband-domain
//! post-processing (X96 recombination, XCh down-mix removal, sum/difference), QMF
//! synthesis and LFE interpolation.

use super::{CoreFrame, DecodedExtension, LFE_FIR, MAX_SLOTS, Synthesis, X96Ready};
use crate::compat::ffmpeg::Policy;
use crate::header::{ArrangementMode, LfeInterpolation};
use crate::qmf::{Qmf, QmfState};
use crate::subframe::{HIST, SubBuf};
use crate::{AudioFrame, ChannelLayout, DecodeError, Speaker};
use triergon_codec::Error;
use triergon_codec::SampleFormat;

/// The output plane for each coded slot and for the LFE signal.
pub(super) struct OutputPlanes {
    pub(super) channels: [usize; MAX_SLOTS],
    pub(super) lfe: Option<usize>,
}

#[derive(Clone, Copy)]
enum PlaneSource {
    Channel(u8),
    Lfe,
}

impl Synthesis {
    /// Charges synthesis scratch, then saves the predictor history and resets filter
    /// banks on output rate changes.
    #[inline(always)]
    pub(super) fn prepare_synthesis(
        &mut self,
        core: &mut SubBuf,
        f: &CoreFrame<'_>,
        nslots: usize,
        new_xch: Option<usize>,
        x96: Option<&mut X96Ready<'_>>,
    ) -> Result<(), Error> {
        let blocks = f.h.blocks;
        let have_x96 = x96.is_some();
        let bands = if have_x96 { 64 } else { 32 };
        if self.tbuf.len() < blocks * bands {
            self.tbuf.try_resize(blocks * bands, 0.0)?;
        }
        let n48 = blocks * 32;
        if have_x96 && f.h.lfe_mode != LfeInterpolation::Off && self.lfe48.len() < n48 {
            self.lfe48.try_resize(n48, 0.0)?;
        }

        let previous_x96 = f.previous_extension == DecodedExtension::X96;
        if f.config_changed || have_x96 != previous_x96 {
            for q in &mut self.qstate {
                q.reset();
            }
            self.lfe2x.reset();
        } else if let Some(slot) = new_xch {
            self.qstate[slot].reset();
        }
        if f.config_changed || f.grows {
            self.lfe_state.reset();
        }
        core.save_history(0..nslots, blocks);
        if let Some(x96) = x96 {
            if !previous_x96 {
                x96.bank.reset();
            }
            x96.rows.save_history(0..f.set.channels, blocks);
        }
        Ok(())
    }

    /// Synthesis: transpose each slot to time-major blocks and run the filter bank
    /// straight into its output plane.
    #[inline(always)]
    pub(super) fn synthesize(
        &mut self,
        core: &SubBuf,
        out: &mut AudioFrame,
        f: &CoreFrame<'_>,
        nslots: usize,
        x96: Option<X96Ready<'_>>,
        plane_of: &[usize; MAX_SLOTS],
    ) {
        let blocks = f.h.blocks;
        if let Some(x96) = x96 {
            synthesize_slots::<1024, 64, 32>(
                x96.rows,
                x96.bank.qmf,
                &mut x96.bank.state,
                &mut self.tbuf,
                &mut out.planes,
                &plane_of[..nslots],
                blocks,
            );
        } else {
            let qmf = if f.h.perfect_reconstruction {
                self.qmf_pr
            } else {
                self.qmf_np
            };
            synthesize_slots::<512, 32, 16>(
                core,
                qmf,
                &mut self.qstate,
                &mut self.tbuf,
                &mut out.planes,
                &plane_of[..nslots],
                blocks,
            );
        }
    }

    /// LFE interpolation into output plane `lp` (with the 2x stage at the X96 rate).
    #[inline(always)]
    pub(super) fn synthesize_lfe(
        &mut self,
        out: &mut AudioFrame,
        lp: usize,
        f: &CoreFrame<'_>,
        have_x96: bool,
        policy: Policy,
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
                &LFE_FIR,
                factor,
                &self.lfe_dec[..ndec],
                &mut self.lfe48[..n48],
                policy,
            );
            self.lfe2x
                .interpolate(&self.lfe48[..n48], &mut plane[..nsamples], policy);
        } else {
            self.lfe_state.interpolate(
                &LFE_FIR,
                factor,
                &self.lfe_dec[..ndec],
                &mut plane[..nsamples],
                policy,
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
    ) -> Result<OutputPlanes, DecodeError> {
        let (h, set) = (&f.h, &f.set);
        let nsamples = h.blocks * if have_x96 { 64 } else { 32 };
        let mut order = [(Speaker::FrontLeft, PlaneSource::Lfe); MAX_SLOTS + 1];
        let mut n = 0;
        for (ch, &sp) in f.speakers.iter().enumerate() {
            order[n] = (sp, PlaneSource::Channel(ch as u8));
            n += 1;
        }
        if xch {
            order[n] = (
                Speaker::BackCenter,
                PlaneSource::Channel(set.channels as u8),
            );
            n += 1;
        }
        if h.lfe_mode != LfeInterpolation::Off {
            order[n] = (Speaker::LowFrequency, PlaneSource::Lfe);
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
        out.sample_format = SampleFormat::Float;
        out.layout = ChannelLayout::new(order.iter().map(|e| e.0))
            .ok_or(DecodeError::Invalid("more than 16 output planes"))?;
        for (i, &(_, src)) in order.iter().enumerate() {
            match src {
                PlaneSource::Channel(channel) => plane_of[usize::from(channel)] = i,
                PlaneSource::Lfe => lfe_plane = Some(i),
            }
        }
        Ok(OutputPlanes {
            channels: plane_of,
            lfe: lfe_plane,
        })
    }
}

/// Recombines X96 rows and restores uncoupled full-band channels in place.
#[inline(always)]
pub(super) fn postprocess_subbands(
    core: &mut SubBuf,
    f: &CoreFrame<'_>,
    xch: bool,
    x96: Option<&mut SubBuf>,
) {
    let (h, set) = (&f.h, &f.set);
    let blocks = h.blocks;
    let (src, sbands) = if let Some(rows) = x96 {
        for ch in 0..set.channels {
            for b in 0..32 {
                let core_row = core.row(ch, b);
                let row = rows.row_mut(ch, b);
                for t in HIST..HIST + blocks {
                    row[t] += core_row[t];
                }
            }
        }
        (rows, 64)
    } else {
        if xch && let Some((l, r)) = surround_pair(h.audio_mode) {
            // Remove the centre-surround contribution from the core surrounds (6.4.1).
            for b in 0..32 {
                for ch in [l, r] {
                    let (row, cs) = core.row_pair_mut(ch, set.channels, b);
                    for (v, &c) in row[HIST..HIST + blocks]
                        .iter_mut()
                        .zip(&cs[HIST..HIST + blocks])
                    {
                        *v -= c * core::f32::consts::FRAC_1_SQRT_2;
                    }
                }
            }
        }
        (core, 32)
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
}

/// Transposes each slot's subband rows and synthesizes its output plane.
#[inline(always)]
fn synthesize_slots<const TAPS: usize, const BANDS: usize, const HALF: usize>(
    source: &SubBuf,
    qmf: &Qmf<TAPS>,
    state: &mut [QmfState<TAPS>],
    scratch: &mut [f32],
    planes: &mut [Vec<f32>],
    plane_of: &[usize],
    blocks: usize,
) {
    let time_major = scratch[..blocks * BANDS].as_chunks_mut::<BANDS>().0;
    for (ch, (&plane, state)) in plane_of.iter().zip(state).enumerate() {
        for b in 0..BANDS {
            let row = &source.row(ch, b)[HIST..HIST + blocks];
            for (block, &value) in time_major.iter_mut().zip(row) {
                block[b] = value;
            }
        }
        let output = planes[plane][..blocks * BANDS].as_chunks_mut::<BANDS>().0;
        for (input, output) in time_major.iter().zip(output) {
            qmf.synth::<BANDS, HALF>(state, input, output);
        }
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
