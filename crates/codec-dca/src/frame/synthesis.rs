//! Output stages: filter bank setup and history, output plane layout, subband-domain
//! post-processing (X96 recombination, XCh down-mix removal, sum/difference), QMF
//! synthesis and LFE interpolation.

use super::{
    CoreFrame, DecodedExtension, LFE_FIR, MAX_SLOTS, QMF_NONPERFECT, QMF_X96, Synthesis, X96Ready,
};
use crate::compat::ffmpeg::Policy;
use crate::header::{ArrangementMode, LfeRate};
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
        if have_x96 && f.h.lfe_rate.is_some() && self.lfe48.len() < n48 {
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
                for history in &mut *x96.bank {
                    history.reset();
                }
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
                &QMF_X96,
                x96.bank,
                &mut self.tbuf,
                &mut out.planes,
                &plane_of[..nslots],
                blocks,
            );
        } else {
            let qmf = if f.h.perfect_reconstruction {
                self.qmf_pr
            } else {
                &QMF_NONPERFECT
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

    /// LFE interpolation into its output plane (with the 2x stage at the X96 rate).
    #[inline(always)]
    pub(super) fn synthesize_lfe(
        &mut self,
        plane: &mut [f32],
        rate: LfeRate,
        blocks: usize,
        extension: DecodedExtension,
        policy: Policy,
    ) {
        let x96 = extension == DecodedExtension::X96;
        let n48 = blocks * 32;
        let input = &self.lfe_dec[..n48 / rate.factor()];
        let core = if x96 {
            &mut self.lfe48[..n48]
        } else {
            &mut plane[..n48]
        };
        self.lfe_state
            .interpolate(&LFE_FIR, rate, input, core, policy);
        if x96 {
            self.lfe2x
                .interpolate(&self.lfe48[..n48], &mut plane[..n48 * 2], policy);
        }
    }

    /// Output plane order (FFmpeg native order) and output format, the frame's storage
    /// charged first. Returns the plane of every coded slot and the LFE plane.
    #[inline(always)]
    pub(super) fn output_layout(
        &mut self,
        out: &mut AudioFrame,
        f: &CoreFrame<'_>,
        extension: DecodedExtension,
    ) -> Result<OutputPlanes, DecodeError> {
        let (h, set) = (&f.h, &f.set);
        let rate_factor = if extension == DecodedExtension::X96 {
            2
        } else {
            1
        };
        let nsamples = h.blocks * 32 * rate_factor;
        let mut order = [(Speaker::FrontLeft, PlaneSource::Lfe); MAX_SLOTS + 1];
        let mut n = 0;
        for (ch, &sp) in f.config.audio_mode.speakers().iter().enumerate() {
            order[n] = (sp, PlaneSource::Channel(ch as u8));
            n += 1;
        }
        if extension == DecodedExtension::Xch {
            order[n] = (
                Speaker::BackCenter,
                PlaneSource::Channel(set.channels as u8),
            );
            n += 1;
        }
        if h.lfe_rate.is_some() {
            order[n] = (Speaker::LowFrequency, PlaneSource::Lfe);
            n += 1;
        }
        let order = &mut order[..n];
        order.sort_by_key(|e| e.0);
        let mut plane_of = [0usize; MAX_SLOTS];
        let mut lfe_plane = None;
        out.try_resize(n, nsamples, &mut self.output_charge)?;
        out.sample_rate = h.sample_rate * rate_factor as u32;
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
    extension: DecodedExtension,
    x96: Option<&mut SubBuf>,
) {
    let (h, set, mode) = (&f.h, &f.set, f.config.audio_mode);
    let samples = HIST..HIST + h.blocks;
    let (src, sbands) = if let Some(rows) = x96 {
        for ch in 0..set.channels {
            for b in 0..32 {
                let residual = &mut rows.row_mut(ch, b)[samples.clone()];
                for (sample, &core) in residual.iter_mut().zip(&core.row(ch, b)[samples.clone()]) {
                    *sample += core;
                }
            }
        }
        (rows, 64)
    } else {
        if extension == DecodedExtension::Xch
            && let Some((l, r)) = mode.surround_pair()
        {
            // Remove the centre-surround contribution from the core surrounds (6.4.1).
            for b in 0..32 {
                for ch in [l, r] {
                    let (row, cs) = core.row_pair_mut(ch, set.channels, b);
                    for (v, &c) in row[samples.clone()].iter_mut().zip(&cs[samples.clone()]) {
                        *v -= c * core::f32::consts::FRAC_1_SQRT_2;
                    }
                }
            }
        }
        (core, 32)
    };
    let front = (h.front_sum_difference || mode == ArrangementMode::SumDifference)
        .then(|| mode.front_pair())
        .flatten();
    let surround = h
        .surround_sum_difference
        .then(|| mode.surround_pair())
        .flatten();
    for (l, r) in [front, surround].into_iter().flatten() {
        for b in 0..sbands {
            let (ll, rr) = src.row_pair_mut(l, r, b);
            for (a, c) in ll[samples.clone()].iter_mut().zip(&mut rr[samples.clone()]) {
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
