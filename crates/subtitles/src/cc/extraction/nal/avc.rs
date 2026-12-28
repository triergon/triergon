//! AVC caption ordering uses H.264 §8.2.1 and Annex C. A frame number
//! gap adds no inferred picture. Operation 5 resets output order but the
//! next LSB comparison uses the previous coded LSB. IDR pictures release
//! prior pictures, regardless of the discard flag.
//!
//! The decoder buffers by reorder depth. It tracks early reordering and
//! may hold startup pictures until the depth and recovery are settled.
//! Late pictures are dropped. A field pair yields one frame in field decode
//! order, with the first field's time. An unpaired field passes its bytes
//! to the next picture.
//!
//! Recovery can start at an IDR, a reference picture named by a recovery
//! point, or at the end of the reorder window above the first intra picture.

mod recovery;
mod start;

use super::{Coding, Decode, Held, Unit, collect};
use crate::cc::extraction::VideoPacket;
use crate::cc::extraction::queue::FrameQueue;
use crate::cc::extraction::rate::Shown;
use crate::cc::video::avc::{self, Sps};
use crate::cc::video::nal::{Codec, Framing};
use recovery::{BWindow, Key, Recovery, StartChoice};
use start::{EarlyHold, NEXT_STEP, Recent, START_WINDOW};
use triergon_core::{Budget, Result};
use triergon_framing::avc::{self as kinds, AvcPocSyntax, AvcPps, AvcSliceHeader, AvcSps};
use triergon_framing::picture_output::levels::max_dpb_frames;
use triergon_framing::picture_output::order::{
    AfterGap, AfterMmco5, AvcOrder, AvcPocCoding, AvcPocFields,
};
use triergon_framing::picture_output::{LateOutput, Marking, NewPicture, Parity, PictureId};

#[derive(Debug)]
pub(super) struct Avc {
    tables: avc::Tables,
    output: AvcState,
    shown: Option<Shown>,
    skip: Option<usize>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct AvcHeld {
    /// The stream had recovered when it was decoded.
    recovered: bool,
    /// An intra picture decoded before the stream recovered.
    key: bool,
    /// Decoded before recovery, the how-manyth picture above the first intra
    /// picture (0 for none).
    above: u32,
    /// The stream's first intra picture before recovery.
    first_key: bool,
}

#[derive(Debug)]
pub(super) enum AvcSet {
    Sps(u8, Option<Sps>),
    Pps(u8, Option<AvcPps>),
}

#[derive(Clone, Copy, Debug)]
pub(super) struct AvcPicture {
    first: avc::Slice,
    second: Option<avc::Slice>,
}

impl Coding for Avc {
    const CODEC: Codec = Codec::Avc;
    const SETS: [u8; 2] = [kinds::SPS, kinds::PPS];
    type Set = AvcSet;
    type Picture = AvcPicture;
    type Fields = AvcHeld;

    fn new(pool: &Budget) -> Self {
        Self {
            tables: avc::Tables::new(pool),
            output: AvcState::new(),
            shown: None,
            skip: None,
        }
    }

    fn replace(&mut self, is_sps: bool, payload: &[u8], _: &mut u16) -> Result<Option<AvcSet>> {
        if is_sps {
            Ok(self
                .tables
                .put_sps(payload)?
                .map(|(id, old)| AvcSet::Sps(id, old)))
        } else {
            Ok(self
                .tables
                .put_pps(payload)?
                .map(|(id, old)| AvcSet::Pps(id, old)))
        }
    }

    fn restore(&mut self, set: AvcSet) {
        match set {
            AvcSet::Sps(id, old) => self.tables.restore_sps(id, old),
            AvcSet::Pps(id, old) => self.tables.restore_pps(id, old),
        }
    }

    fn forget_repeats(&mut self) {
        self.tables.forget_repeats();
    }

    fn read(&mut self, unit: &mut Unit<AvcPicture>, kind: u8, nal: &[u8]) -> Result<()> {
        if matches!(kind, kinds::SLICE | kinds::IDR) {
            match &mut unit.picture {
                None => {
                    unit.picture = self.tables.slice(nal).map(|first| AvcPicture {
                        first,
                        second: None,
                    });
                }
                Some(picture) if picture.second.is_none() => {
                    picture.second = self.tables.slice(nal).filter(|slice| {
                        slice.header.bottom_field.is_some()
                            && slice.header.bottom_field != picture.first.header.bottom_field
                    });
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn apply(
        decode: &mut Decode<Self>,
        unit: Unit<AvcPicture>,
        packet: VideoPacket<'_>,
        recovery: Option<u32>,
        out: &mut FrameQueue,
    ) -> Result<Option<bool>> {
        let Some(AvcPicture { first, second }) = unit.picture else {
            decode.captions.bytes.truncate(unit.start);
            return Ok(Some(false));
        };
        let Some(sps) = decode.codec.tables.sps(first.sps_id) else {
            return Ok(None);
        };
        let ticks = if first.header.bottom_field.is_some() {
            1
        } else {
            2
        };
        let mut held = decode.hold(packet, unit.start, sps.timing(), ticks);
        if decode.codec.output.decoded == 0
            && held.duration.is_none()
            && matches!(decode.framing, Framing::Lengths(_))
        {
            decode.codec.shown = Some(Shown::new(decode.time_base));
        }
        if let Some(shown) = &decode.codec.shown {
            held.duration = held.duration.or(shown.early());
        }
        let untimed = decode.avc_picture(first, recovery, held, out)?;
        if let Some(shown) = &mut decode.codec.shown {
            shown.settle(decode.time_base);
        }
        if let Some(slice) = second {
            let end = decode.captions.bytes.len();
            decode.avc_picture(
                slice,
                None,
                Held {
                    start: end,
                    end,
                    ..held
                },
                out,
            )?;
        }
        Ok(Some(untimed))
    }

    fn before_finish(decode: &mut Decode<Self>) {
        if decode.codec.output.deferred {
            decode.resolve_recovery();
        }
        if decode.codec.output.b_window == BWindow::Open {
            decode.codec.output.b_window = BWindow::Closed;
            decode.choose_start();
        }
    }

    fn finish_output(decode: &mut Decode<Self>, out: &mut FrameQueue) -> Result<()> {
        decode.emit_avc(out)?;
        decode.codec.output.first_field = None;
        Ok(())
    }

    fn shown(&self) -> Option<&Shown> {
        self.shown.as_ref()
    }

    fn choosing(&self) -> bool {
        self.output.choice.is_some()
    }

    fn record_kept(&mut self, avc: AvcHeld, index: usize) {
        if let Some(choice) = &mut self.output.choice {
            if avc.first_key {
                choice.key = Some(index);
            } else if avc.above == 1 {
                choice.above = Some(index);
            }
        }
    }

    fn take_skip(&mut self) -> Option<usize> {
        self.skip.take()
    }
}

/// H.264: a picture with a lower order count than the last this many
/// decoded makes the pictures waiting leave first and does not raise the
/// depth; one below only the last 15 is late.
const FAR_BACK: usize = 16;

/// An H.264 first field waiting for its second.
#[derive(Clone, Copy, Debug)]
struct FirstField {
    id: PictureId,
    frame_num: u16,
    parity: Parity,
}

/// H.264 output state between pictures.
// Keep the 64-bit field offsets stable for the picture loop.
#[cfg_attr(target_pointer_width = "64", repr(C))]
#[derive(Clone, Copy, Debug, Default)]
struct AvcState {
    choice: Option<StartChoice>,
    /// The reorder depth a bitstream restriction states, if the SPS has one.
    stated: Option<u32>,
    /// The start hold: how the start of the stream settles its depth.
    early: EarlyHold,
    /// The order count of the last picture decoded.
    previous: Option<i32>,
    recovery: Recovery,
    /// Pictures from this order count on are recovered: a recovery point
    /// above the first intra picture.
    recovered_from: Option<i32>,
    /// Pictures with a lower order count than this are dropped.
    floor: Option<i32>,
    late: LateOutput,
    /// The first intra picture decoded before recovery.
    key: Option<Key>,
    first_field: Option<FirstField>,
    recent: Recent,
    order: AvcOrder,
    /// The reorder depth.
    depth: u32,
    /// Pictures decoded.
    decoded: u32,
    /// MaxDpbFrames of the SPS (Table A-1).
    dpb_frames: u32,
    /// The start of the stream is held until `early` ends.
    holds: bool,
    /// A B picture has been decoded (no bitstream restriction).
    b_seen: bool,
    /// Pictures above the first intra picture were counted during the start
    /// hold, their recovery not yet decided.
    deferred: bool,
    /// Packets give the duration estimate no time: the start hold's depth
    /// rose from 0 to 1 and the hold has not ended.
    untimed_run: bool,
    b_window: BWindow,
}

impl AvcState {
    /// The state before the first picture. After a picture with
    /// `memory_management_control_operation` 5 the order counts take its coded
    /// `pic_order_cnt_lsb`, and after a gap in `frame_num` FrameNumOffset stays
    /// that of the last picture, as the module documentation describes.
    fn new() -> Self {
        Self {
            order: AvcOrder::new(AfterMmco5::CodedLsb, AfterGap::OffsetKept),
            ..Self::default()
        }
    }

    /// The picture's stored order count (8.2.1), whether a gap in
    /// `frame_num` (8.2.5.2) comes before it, and the parity of a field.
    #[inline(always)]
    fn order_count(&mut self, slice: &avc::Slice, sps: &Sps) -> (i32, bool, Option<Parity>) {
        let fields = &sps.fields;
        let header = &slice.header;
        let coding = match fields.poc {
            AvcPocSyntax::Lsb { bits } => AvcPocCoding::Lsb {
                lsb: header.pic_order_cnt_lsb,
                log2_max_lsb: u32::from(bits),
                delta_bottom: header.delta_pic_order_cnt_bottom,
            },
            AvcPocSyntax::Cycle {
                offset_for_non_ref_pic,
                offset_for_top_to_bottom_field,
                ..
            } => AvcPocCoding::Cycle {
                offset_for_non_ref_pic,
                offset_for_top_to_bottom_field,
                offsets_for_ref_frame: &sps.cycle[..],
                delta: header.delta_pic_order_cnt,
            },
            AvcPocSyntax::FrameNum => AvcPocCoding::FrameNum,
        };
        let gap = !slice.idr
            && self
                .order
                .gap(
                    u32::from(header.frame_num),
                    u32::from(fields.frame_num_bits),
                )
                .next()
                .is_some();
        let parity = header
            .bottom_field
            .map(|bottom| if bottom { Parity::Bottom } else { Parity::Top });
        let poc = self.order.next(&AvcPocFields {
            idr: slice.idr,
            reference: slice.reference,
            frame_num: u32::from(header.frame_num),
            log2_max_frame_num: u32::from(fields.frame_num_bits),
            field: parity,
            mmco5: header.mmco5,
            coding,
        });
        (poc.stored_poc, gap, parity)
    }

    /// Takes the SPS's reorder depth if a bitstream restriction states one
    /// (a new or changed one replaces the depth; without one it starts at 0
    /// again), its MaxDpbFrames (Table A-1), and whether the start is held.
    #[inline(always)]
    fn configure(&mut self, fields: &AvcSps) {
        let stated = fields.vui.max_num_reorder_frames;
        if stated != self.stated {
            self.depth = stated.unwrap_or(0);
        }
        self.stated = stated;
        self.dpb_frames = max_dpb_frames(
            fields.profile_idc,
            fields.constraint_set3,
            fields.level_idc,
            fields.frame_mbs,
        )
        .unwrap_or(16);
        self.holds = self.stated.is_none() && self.dpb_frames >= 2;
    }

    /// Counts the picture against the start hold, whose early decoder it
    /// feeds while the hold lasts; returns whether its packet is in an
    /// untimed run. Then the picture joins the recent order counts.
    #[inline(always)]
    fn start_hold(
        &mut self,
        slice: &avc::Slice,
        order: i32,
        displaced: u32,
        gap: bool,
        stored: usize,
    ) -> bool {
        let header = &slice.header;
        if self.decoded == 1 {
            self.early.uncounted_first = !slice.idr && header.intra() && header.frame_num == 0;
        }
        let mut untimed = false;
        if !self.early.ended {
            let before = self.early.depth;
            self.early
                .picture(order, displaced, header.bipredictive(), gap);
            let index = self.decoded.saturating_sub(1);
            self.early.ended = self.early.ends(index, self.dpb_frames, stored);
            // Without a bitstream restriction, once the hold's depth rises
            // from 0 to 1 the packets until the hold ends give no time, but
            // for those of B pictures; a rise above 1 ends the run.
            let after = self.early.depth;
            if after > 1 || self.early.ended {
                self.untimed_run = false;
            }
            untimed = self.untimed_run && !header.bipredictive();
            if self.stated.is_none() && before == 0 && after == 1 && !self.early.ended {
                self.untimed_run = true;
            }
        }
        self.recent.push(order);
        self.previous = Some(order);
        untimed
    }
}

impl Decode<Avc> {
    /// Decodes an H.264 picture; returns whether its packet is in an untimed
    /// run.
    fn avc_picture(
        &mut self,
        slice: avc::Slice,
        recovery: Option<u32>,
        mut held: Held<AvcHeld>,
        out: &mut FrameQueue,
    ) -> Result<bool> {
        let Some(sps) = self.codec.tables.sps(slice.sps_id) else {
            return Ok(false);
        };
        let fields = sps.fields;
        let (order, gap, parity) = self.codec.output.order_count(&slice, sps);
        if self.avc_second_field(&slice, order, parity, &mut held, out)? {
            return Ok(false);
        }
        self.codec.output.configure(&fields);
        if slice.idr || slice.header.mmco5 {
            self.avc_output_waiting(out)?;
            self.codec.output.recent.clear();
        }
        self.avc_count(&slice.header);
        let (displaced, far) =
            self.avc_reorder_depth(&slice.header, &fields, gap, order, &held, out)?;
        let stored = self.pictures.len();
        let untimed = self
            .codec
            .output
            .start_hold(&slice, order, displaced, gap, stored);
        let (first_key, unrecovered) =
            self.avc_recovery(&slice, recovery, &fields, order, &mut held.fields);
        self.avc_store(
            &slice,
            parity,
            order,
            first_key,
            unrecovered,
            far,
            held,
            out,
        )?;
        Ok(untimed)
    }

    /// The second field of a pair joins the first's frame: `true` once it
    /// has. A first field without its pair is dropped and its caption bytes
    /// go to this picture (`h264-fields-lone-ts`).
    #[inline(always)]
    fn avc_second_field(
        &mut self,
        slice: &avc::Slice,
        order: i32,
        parity: Option<Parity>,
        held: &mut Held<AvcHeld>,
        out: &mut FrameQueue,
    ) -> Result<bool> {
        let Some(first) = self.codec.output.first_field.take() else {
            return Ok(false);
        };
        if let Some(parity) = parity
            && parity != first.parity
            && first.frame_num == slice.header.frame_num
            && !slice.idr
        {
            let store = NewPicture {
                poc: order,
                marking: Marking::Unused,
                output: true,
                field: Some(parity),
                hold: false,
            };
            let joined = self.pictures.avc_store_second_field(
                first.id,
                store,
                *held,
                collect(&mut self.leaving, &mut self.leaving_full),
                |frame, second| {
                    if frame.end == second.start {
                        frame.end = second.end;
                    }
                },
            );
            if joined.is_ok() {
                self.emit_avc(out)?;
                self.bump_avc(out)?;
                return Ok(true);
            }
        } else if let Some(lone) = self.pictures.take(first.id)
            && lone.end == held.start
        {
            held.start = lone.start;
        }
        Ok(false)
    }

    /// Outputs every picture waiting and starts the late-output and floor
    /// rules again.
    #[inline(always)]
    fn avc_output_waiting(&mut self, out: &mut FrameQueue) -> Result<()> {
        while self
            .pictures
            .bump(collect(&mut self.leaving, &mut self.leaving_full))
        {}
        self.emit_avc(out)?;
        let state = &mut self.codec.output;
        state.late.restart();
        state.floor = None;
        Ok(())
    }

    /// Counts the picture decoded, and closes the [`BWindow`] at its first B
    /// picture or its end.
    #[inline(always)]
    fn avc_count(&mut self, header: &AvcSliceHeader) {
        let state = &mut self.codec.output;
        state.decoded = state.decoded.saturating_add(1);
        if state.b_window == BWindow::Open {
            if header.bipredictive() && state.decoded <= START_WINDOW + 1 {
                state.b_window = BWindow::Seen;
                self.choose_start();
            } else if state.decoded > START_WINDOW + 1 {
                state.b_window = BWindow::Closed;
                self.choose_start();
            }
        }
    }

    /// The pictures of the last 16 above the picture, and whether it lies
    /// below all of them; the reorder depth grows as the module
    /// documentation describes.
    #[inline(always)]
    fn avc_reorder_depth(
        &mut self,
        header: &AvcSliceHeader,
        fields: &AvcSps,
        gap: bool,
        order: i32,
        held: &Held<AvcHeld>,
        out: &mut FrameQueue,
    ) -> Result<(u32, bool)> {
        let state = &mut self.codec.output;
        let displaced = state.recent.above(order);
        // Far below the last pictures decoded: the pictures waiting leave
        // first, it does not raise the depth, and no floor drops it (observed
        // with a B picture below the intra picture).
        let far = state.recent.len >= FAR_BACK && state.recent.last(FAR_BACK).all(|q| order < q);
        if far {
            self.avc_output_waiting(out)?;
        } else if state.stated.is_none() {
            state.depth = state.depth.max(displaced);
            if header.bipredictive() {
                // After a B picture at least one picture waits (observed
                // with a B picture in order at index 1).
                state.b_seen = true;
            }
            // At depth 0, a picture more than NEXT_STEP above the one
            // before it raises the depth to 1, unless a gap in
            // `frame_num` comes before it.
            if state.depth == 0
                && (!gap || fields.gaps_in_frame_num_allowed)
                && state
                    .previous
                    .is_some_and(|p| order > p.saturating_add(NEXT_STEP))
            {
                state.depth = 1;
            }
        } else if displaced > 0 && header.bipredictive() && state.decoded <= START_WINDOW + 1 {
            // A stated depth of 0 becomes 1.
            state.depth = state.depth.max(1);
        }
        if let Some(shown) = &mut self.codec.shown {
            shown.picture(held.pts, header.bipredictive().then_some(displaced > 0));
        }
        Ok((displaced, far))
    }

    /// Stores the picture, without the processes of C.4.5: pictures leave by
    /// the reorder depth instead, and a first field waits for its second.
    /// With a bitstream restriction a reference picture in the start window
    /// takes a buffer, so the pictures beyond the depth leave first.
    #[expect(
        clippy::too_many_arguments,
        reason = "One seam of the picture decode, inlined into it; the facts it stores are those decoded before it."
    )]
    #[inline(always)]
    fn avc_store(
        &mut self,
        slice: &avc::Slice,
        parity: Option<Parity>,
        order: i32,
        first_key: bool,
        unrecovered: bool,
        far: bool,
        mut held: Held<AvcHeld>,
        out: &mut FrameQueue,
    ) -> Result<()> {
        let state = &self.codec.output;
        if !far && state.stated.is_some() && slice.reference && state.decoded <= START_WINDOW + 1 {
            let depth = state.depth as usize;
            self.pictures.bump_while_waiting_more_than(
                depth,
                collect(&mut self.leaving, &mut self.leaving_full),
            );
            self.emit_avc(out)?;
        }
        let state = &self.codec.output;
        held.fields.recovered = state.recovery == Recovery::Complete && !unrecovered
            || state.recovered_from.is_some_and(|from| order >= from);
        let new = NewPicture {
            poc: order,
            output: true,
            marking: Marking::Unused,
            field: parity,
            hold: parity.is_some(),
        };
        let id = self
            .pictures
            .store(new, held)
            .map_err(|refusal| refusal.error)?;
        if first_key && let Some(key) = &mut self.codec.output.key {
            key.id = Some(id);
        }
        if let Some(parity) = parity {
            self.codec.output.first_field = Some(FirstField {
                id,
                frame_num: slice.header.frame_num,
                parity,
            });
        }
        self.bump_avc(out)?;
        Ok(())
    }

    /// Outputs H.264 pictures while more wait than the reorder depth: none
    /// while the start is held or a first field waits for its second, and at
    /// least one waits in the start window and, without a bitstream
    /// restriction, after a B picture.
    fn bump_avc(&mut self, out: &mut FrameQueue) -> Result<()> {
        let state = &self.codec.output;
        // Pictures leave by frames: none while a first field waits for its
        // second (`h264-fields-packed-ts`).
        if state.first_field.is_some() || state.holds && !state.early.ended {
            return Ok(());
        }
        let index = state.decoded.saturating_sub(1);
        let mut depth = state.depth as usize;
        let analysing = self.codec.shown.is_some_and(|shown| shown.waits());
        if index < START_WINDOW || state.b_seen && state.stated.is_none() || analysing {
            depth = depth.max(1);
        }
        self.pictures.bump_while_waiting_more_than(
            depth,
            collect(&mut self.leaving, &mut self.leaving_full),
        );
        self.emit_avc(out)
    }

    /// Outputs the H.264 pictures that left, dropping those not recovered,
    /// below the floor or late.
    fn emit_avc(&mut self, out: &mut FrameQueue) -> Result<()> {
        let mut at = 0;
        while at < self.leaving.len() {
            let (poc, held) = self.leaving[at];
            at += 1;
            let state = &mut self.codec.output;
            let avc = held.fields;
            if !avc.recovered && !avc.key {
                continue;
            }
            if state.floor.is_some_and(|floor| poc < floor) {
                continue;
            }
            if state.late.is_late(poc) {
                continue;
            }
            state.late.admit(poc);
            if avc.key {
                state.recovery = Recovery::Complete;
            }
            if let Some(shown) = &mut self.codec.shown {
                shown.output();
            }
            self.output(held, out)?;
        }
        self.leaving.clear();
        Ok(())
    }
}
