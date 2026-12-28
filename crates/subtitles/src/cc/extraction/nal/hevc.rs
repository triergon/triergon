//! HEVC caption ordering uses H.265 §8.3 and Annex C. Decoding starts
//! at the first IRAP. RASL pictures of a new sequence pass their captions
//! to the next decoded picture.
//!
//! A new or changed SPS at an IRAP starts another sequence. An IRAP with
//! NoRaslOutputFlag releases queued pictures unless it is a CRA or
//! requests discarding the prior pictures. A non-IRAP after a sequence
//! or bitstream end releases the queue before decoding.

use super::{Coding, Decode, Held, Unit, collect};
use crate::cc::extraction::VideoPacket;
use crate::cc::extraction::queue::FrameQueue;
use crate::cc::video::hevc::{self, Reference};
use crate::cc::video::nal::Codec;
use triergon_core::{Budget, BudgetVec, Result};
use triergon_framing::hevc as kinds;
use triergon_framing::picture_output::order::{HevcOrder, HevcPocFields};
use triergon_framing::picture_output::{self, HevcLimits};

#[derive(Debug)]
pub(super) struct Hevc {
    tables: hevc::Tables,
    output: HevcState,
    pending: Option<usize>,
    references: BudgetVec<Reference>,
}

#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "Replaced parameter sets stay in charged rollback storage."
)]
pub(super) enum HevcSet {
    Sps(hevc::ReplacedSps),
    Pps(u8, Option<hevc::Pps>),
}

#[derive(Clone, Copy, Debug)]
pub(super) struct HevcPicture {
    slice: hevc::Slice,
    end_after: bool,
}

impl Coding for Hevc {
    const CODEC: Codec = Codec::Hevc;
    const SETS: [u8; 2] = [kinds::SPS, kinds::PPS];
    type Set = HevcSet;
    type Picture = HevcPicture;
    type Fields = ();

    fn new(pool: &Budget) -> Self {
        Self {
            tables: hevc::Tables::new(pool),
            output: HevcState::default(),
            pending: None,
            references: BudgetVec::new(pool),
        }
    }

    fn replace(
        &mut self,
        is_sps: bool,
        payload: &[u8],
        changed: &mut u16,
    ) -> Result<Option<HevcSet>> {
        if is_sps {
            Ok(self.tables.put_sps(payload)?.map(|old| {
                if old.sps.is_some() {
                    *changed |= 1 << old.id;
                }
                HevcSet::Sps(old)
            }))
        } else {
            Ok(self
                .tables
                .put_pps(payload)?
                .map(|(id, old)| HevcSet::Pps(id, old)))
        }
    }

    fn restore(&mut self, set: HevcSet) {
        match set {
            HevcSet::Sps(old) => self.tables.restore_sps(old),
            HevcSet::Pps(id, old) => self.tables.restore_pps(id, old),
        }
    }

    fn forget_repeats(&mut self) {
        self.tables.forget_repeats();
    }

    fn read(&mut self, unit: &mut Unit<HevcPicture>, kind: u8, nal: &[u8]) -> Result<()> {
        if matches!(kind, kinds::EOS | kinds::EOB) {
            if let Some(picture) = &mut unit.picture {
                picture.end_after = true;
            } else {
                unit.after_end = true;
            }
        } else if kinds::is_slice(kind) && unit.picture.is_none() {
            unit.picture = self
                .tables
                .slice(nal, &mut self.references)?
                .map(|slice| HevcPicture {
                    slice,
                    end_after: false,
                });
        }
        Ok(())
    }

    fn apply(
        decode: &mut Decode<Self>,
        unit: Unit<HevcPicture>,
        packet: VideoPacket<'_>,
        _: Option<u32>,
        out: &mut FrameQueue,
    ) -> Result<Option<bool>> {
        decode.codec.output.after_end = unit.after_end;
        decode.codec.changed(unit.changed_sps);
        let Some(HevcPicture { slice, end_after }) = unit.picture else {
            decode.codec.pending = Some(unit.start);
            return Ok(Some(false));
        };
        let Some(sps) = decode.codec.tables.sps(slice.sps_id) else {
            return Ok(None);
        };
        let fields = sps.fields;
        let held = decode.hold(packet, unit.start, fields.timing, 1);
        decode.hevc_picture(slice, fields, unit.after_end, held, out)?;
        if end_after {
            decode.codec.output.after_end = true;
        }
        Ok(Some(false))
    }

    fn finish_output(decode: &mut Decode<Self>, out: &mut FrameQueue) -> Result<()> {
        decode.emit(out)?;
        decode.codec.pending = None;
        Ok(())
    }

    fn after_end(&self) -> bool {
        self.output.after_end
    }

    fn changed(&mut self, sets: u16) {
        self.output.changed_sps |= sets;
    }

    fn pending(&self) -> Option<usize> {
        self.pending
    }

    fn keep_pending(&mut self, start: usize) {
        self.pending = Some(start);
    }
}

/// HEVC: the pictures stored beyond the SPS's buffer size and this many are
/// removed, oldest first, once they have been output or are not to be. A
/// conforming stream stores no more than the buffer size (C.4); reference
/// picture sets naming pictures by order count LSBs can keep more, without
/// bound.
const HEVC_SLACK: usize = 2;

/// HEVC decoding state between pictures.
#[derive(Clone, Copy, Debug, Default)]
struct HevcState {
    order: HevcOrder,
    /// An IRAP picture has been decoded.
    started: bool,
    /// An end of sequence or end of bitstream NAL unit came after the last
    /// picture decoded.
    after_end: bool,
    /// NoRaslOutputFlag of the last IRAP picture.
    no_rasl_output: bool,
    /// The SPS of the last picture decoded, and the ids of the SPSs whose
    /// content changed since.
    active_sps: Option<u8>,
    changed_sps: u16,
}

impl Decode<Hevc> {
    fn hevc_picture(
        &mut self,
        slice: hevc::Slice,
        sps: hevc::SpsFields,
        after_end: bool,
        held: Held<()>,
        out: &mut FrameQueue,
    ) -> Result<()> {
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
            picture_output::HevcPicture {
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
