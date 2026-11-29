//! HEVC caption ordering uses H.265 §8.3 and Annex C. Decoding starts
//! at the first IRAP. RASL pictures of a new sequence pass their captions
//! to the next decoded picture.
//!
//! A new or changed SPS at an IRAP starts another sequence. An IRAP with
//! NoRaslOutputFlag releases queued pictures unless it is a CRA or
//! requests discarding the prior pictures. A non-IRAP after a sequence
//! or bitstream end releases the queue before decoding.

use super::{Decode, Held, Hevc, collect};
use crate::cc::extraction::queue::FrameQueue;
use crate::cc::video::hevc::{self, Reference};
use triergon_framing::hevc as kinds;
use triergon_framing::picture_output::order::{HevcOrder, HevcPocFields};
use triergon_framing::picture_output::{HevcLimits, HevcPicture};

/// HEVC: the pictures stored beyond the SPS's buffer size and this many are
/// removed, oldest first, once they have been output or are not to be. A
/// conforming stream stores no more than the buffer size (C.4); reference
/// picture sets naming pictures by order count LSBs can keep more, without
/// bound.
const HEVC_SLACK: usize = 2;

/// HEVC decoding state between pictures.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct HevcState {
    order: HevcOrder,
    /// An IRAP picture has been decoded.
    started: bool,
    /// An end of sequence or end of bitstream NAL unit came after the last
    /// picture decoded.
    pub(super) after_end: bool,
    /// NoRaslOutputFlag of the last IRAP picture.
    no_rasl_output: bool,
    /// The SPS of the last picture decoded, and the ids of the SPSs whose
    /// content changed since.
    active_sps: Option<u8>,
    pub(super) changed_sps: u16,
}

impl Decode<Hevc> {
    pub(super) fn hevc_picture(
        &mut self,
        slice: hevc::Slice,
        sps: hevc::SpsFields,
        after_end: bool,
        held: Held<()>,
        out: &mut FrameQueue,
    ) -> triergon_core::Result<()> {
        let state = &mut self.codec.output;
        let kind = slice.nal_type;
        let irap = kinds::is_irap(kind);
        // An IRAP picture activating another SPS, or one whose content
        // changed, starts a new sequence after the pictures waiting are output.
        let new_sps = irap
            && state.started
            && !after_end
            && (state.active_sps != Some(slice.sps_id)
                || state.changed_sps & 1 << slice.sps_id != 0);
        if irap {
            state.no_rasl_output = kinds::is_idr(kind)
                || kinds::is_bla(kind)
                || !state.started
                || after_end
                || new_sps;
        }
        if !state.started && !irap || kinds::is_rasl(kind) && state.no_rasl_output {
            // Not decoded: its bytes go to the next picture decoded.
            self.codec.pending = Some(held.start);
            return Ok(());
        }
        self.codec.pending = None;
        let first = !state.started;
        state.started = true;
        state.after_end = false;
        state.active_sps = Some(slice.sps_id);
        state.changed_sps &= !(1 << slice.sps_id);
        let no_rasl_output = irap && state.no_rasl_output;
        let poc = state.order.next(HevcPocFields {
            irap_no_rasl_output: no_rasl_output,
            lsb: slice.poc_lsb,
            log2_max_lsb: sps.log2_max_lsb,
            tid0_anchor: slice.temporal_id == 0
                && !kinds::is_rasl(kind)
                && !kinds::is_radl(kind)
                && !kinds::is_sub_layer_non_ref(kind),
        });
        let limits = HevcLimits {
            max_dec_pic_buffering: None,
            ..sps.limits
        };
        let holding = sps.max_dec_pic_buffering as usize + 1;
        // Observed: room is made before the reference picture set applies.
        self.pictures
            .bump_while_holding(holding, collect(&mut self.leaving, &mut self.leaving_full));
        if no_rasl_output {
            self.pictures.mark_unused();
        } else {
            let max_lsb = 1i64 << sps.log2_max_lsb;
            let references = self.codec.references.as_slice();
            self.pictures.retain_references(|stored, _| {
                references.iter().any(|&reference| match reference {
                    Reference::Delta(delta) => {
                        i64::from(poc) + i64::from(delta) == i64::from(stored)
                    }
                    Reference::LongDelta(delta) => i64::from(poc) + delta == i64::from(stored),
                    Reference::Lsb(lsb) => i64::from(stored) & (max_lsb - 1) == i64::from(lsb),
                })
            });
        }
        if after_end && !irap || new_sps {
            while self
                .pictures
                .bump(collect(&mut self.leaving, &mut self.leaving_full))
            {}
        }
        self.pictures.hevc_remove(
            HevcPicture {
                irap_no_rasl_output: no_rasl_output,
                cra: kind == kinds::CRA,
                first,
                no_output_of_prior_pics: slice.no_output_of_prior_pics,
            },
            limits,
            collect(&mut self.leaving, &mut self.leaving_full),
        );
        self.pictures.remove_oldest_beyond(
            sps.max_dec_pic_buffering as usize + HEVC_SLACK,
            collect(&mut self.leaving, &mut self.leaving_full),
        );
        self.pictures
            .hevc_store(
                poc,
                slice.pic_output,
                held,
                limits,
                collect(&mut self.leaving, &mut self.leaving_full),
            )
            .map_err(|refusal| refusal.error)?;
        self.emit(out)
    }
}
