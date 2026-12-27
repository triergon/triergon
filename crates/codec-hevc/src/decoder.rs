//! Picture-level decoding: NAL dispatch, parameter set activation, POC (8.3.1), RPS (8.3.2),
//! unavailable reference generation (8.3.3), reference picture lists (8.3.4), collocated
//! picture (8.3.5) and in-loop filters (8.7). The decoded picture buffer, its marking and
//! its output and removal (C.5.2) are `triergon-framing`'s `DecodedPictures`.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::ctu::{RefEntry, RefLists, Scratch, SliceDecoder};
use crate::nal::{self, NalHeader};
use crate::output::OutInfo;
use crate::picture::{AnyFrame, ColMotion, ColMv, Frame, FramePool, FrameRef, Pixel};
use crate::ps::{self, Active, Layout, Pps, Shared, Sps};
use crate::slice::{self, SliceHeader, SliceType};
use crate::state::{PicState, SaoKind, SliceInfo};
use crate::{DecodeError, Picture, Result};
use crate::{deblock, sao};
use triergon_codec::{Budget, BudgetVec, Charged, PictureView, VideoDecoder};
use triergon_framing::picture_output::{
    DecodedPictures, HevcLimits, HevcPicture, Leave, Marking, NewPicture, Parity, View,
};
use triergon_framing::{hevc, nal::AnnexBUnits};

/// Storage limits of one decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Bytes of live storage that depends on the stream: decoded and reference pictures
    /// (also while a caller holds them), the frame pool, collocated motion, per-picture
    /// block and CTB maps, parameter sets, tile and scan tables, the SAO band buffer and
    /// the RBSP of the NAL unit being parsed.
    ///
    /// The default, 1.25 GiB, holds the largest picture the level 6.2 size cap accepts
    /// (8192×4352, 107 MB in 10-bit storage) in the 6-picture DPB level 6.2 allows at
    /// that size, plus the frame pool and two held output pictures (nine frames,
    /// 963 MB), and about 70 MB of motion, maps and tables, with about 30% to spare.
    pub live_storage_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            live_storage_bytes: 1280 << 20,
        }
    }
}

/// The session view of the decoder. A received picture is held until the next call, so
/// its frame returns to the pool exactly when the inherent API's would.
impl VideoDecoder for Decoder {
    type Error = DecodeError;

    fn send(&mut self, au: &[u8], pts: Option<i64>) -> Result<()> {
        self.ctx.held = None;
        Decoder::send(self, au, pts)
    }
    fn receive(&mut self) -> Option<PictureView<'_>> {
        self.ctx.held = self.ctx.out.pop_front();
        Some(self.ctx.held.as_ref()?.view())
    }
    fn flush(&mut self) {
        self.ctx.held = None;
        Decoder::flush(self);
    }
    fn reset(&mut self) {
        self.ctx.held = None;
        Decoder::reset(self);
    }
}

/// A picture of the decoded picture buffer, which keeps its order count and marking.
#[derive(Debug)]
struct DpbPic {
    frame: FrameRef,
    col: Arc<ColMotion>,
    pts: Option<i64>,
    info: Arc<OutInfo>,
}

#[derive(Debug)]
struct CurPic {
    frame: AnyFrame,
    poc: i32,
    active: Active,
    /// Where the last slice segment admitted starts, in tile scan order.
    last_segment_ts: u32,
    output: bool,
    pts: Option<i64>,
    prev_sh: Option<SliceHeader>,
    /// DPB indices for RefPicSetStCurrBefore / StCurrAfter / LtCurr.
    st_before: Vec<usize>,
    st_after: Vec<usize>,
    lt_curr: Vec<usize>,
    info: Arc<OutInfo>,
    /// Collocated motion of this picture, filled when it is finished.
    col: ColMotion,
}

impl CurPic {
    /// The header of a slice segment that continues this picture: it names the picture's
    /// PPS (7.4.7.1), is read with the picture's parameter sets whatever was stored under
    /// their ids since (7.4.2.4.2), and starts after the segments before it (7.4.2.4.5).
    fn next_segment(&self, rbsp: &[u8], h: NalHeader, pps_id: u8) -> Result<SliceHeader> {
        let active = &self.active;
        if active.pps().id != pps_id {
            return Err(DecodeError::Invalid("PPS changed within a picture"));
        }
        let prev = self.prev_sh.as_ref();
        let sh = slice::parse_slice_header(rbsp, h.nal_unit_type, h.temporal_id, active, prev)?;
        if active.layout().ctb_addr_rs_to_ts[sh.segment_address as usize] <= self.last_segment_ts {
            return Err(DecodeError::Invalid("slice_segment_address"));
        }
        Ok(sh)
    }

    /// Admits the slice segment of `sh` to this picture: its reference picture lists
    /// over `dpb` and its index in `slices`, which has room for it. A slice counts once
    /// its state is recorded, so a refused one leaves nothing, neither an index nor a
    /// header, that later slices of the picture could reach.
    fn admit(
        &mut self,
        sh: &SliceHeader,
        dpb: &[View<'_, DpbPic>],
        slices: &mut BudgetVec<SliceInfo>,
    ) -> Result<([[Option<usize>; 16]; 2], u16)> {
        let mut info = SliceInfo {
            beta_offset_div2: sh.beta_offset_div2,
            tc_offset_div2: sh.tc_offset_div2,
            lf_across_slices: sh.loop_filter_across_slices,
            // Only indices in an active reference list are read.
            ref_poc: [[i32::MIN; 16]; 2],
            ref_lt: [[false; 16]; 2],
        };
        let lists = ref_pic_lists(self, sh, dpb, &mut info)?;
        let slice_idx = u16::try_from(slices.len())
            .map_err(|_| DecodeError::Invalid("too many slice segments in a picture"))?;
        // Cannot fail: `reserve_slice` made room before the picture state changed.
        slices.try_push(info).map_err(|e| e.error)?;
        if !sh.dependent_slice_segment {
            self.prev_sh = Some(sh.clone());
        }
        self.last_segment_ts = self.active.layout().ctb_addr_rs_to_ts[sh.segment_address as usize];
        Ok((lists, slice_idx))
    }
}

/// Coded video sequence entry and the associated IRAP's NoRaslOutputFlag (8.1.3).
#[derive(Clone, Copy, Debug)]
#[repr(u8)] // The tag and flag fit in the 64-bit context's tail padding.
enum SequenceEntry {
    /// A picture has begun in the current coded video sequence.
    Running { skip_rasl: bool },
    /// An EOS unit was read. The next IRAP starts a coded video sequence.
    AfterEos { skip_rasl: bool },
    /// Joining a bitstream: skip pictures until the first IRAP.
    AwaitingIrap,
    /// The first IRAP had NoRaslOutputFlag 1, but picture 0 has not started.
    FirstIrapSeen,
}

impl SequenceEntry {
    fn is_first_picture(self) -> bool {
        matches!(self, Self::AwaitingIrap | Self::FirstIrapSeen)
    }

    fn suppresses_rasl(self) -> bool {
        match self {
            Self::Running { skip_rasl } | Self::AfterEos { skip_rasl } => skip_rasl,
            Self::FirstIrapSeen => true,
            Self::AwaitingIrap => false,
        }
    }

    fn observe_irap(&mut self, nal_type: u8) {
        *self = match *self {
            Self::AwaitingIrap | Self::FirstIrapSeen => Self::FirstIrapSeen,
            Self::AfterEos { .. } => Self::AfterEos { skip_rasl: true },
            Self::Running { .. } => Self::Running {
                skip_rasl: hevc::is_idr(nal_type) || hevc::is_bla(nal_type),
            },
        };
    }

    /// The IRAP picture observed starts a coded video sequence whatever its type.
    fn begin_sequence(&mut self) {
        if let Self::Running { skip_rasl } = self {
            *skip_rasl = true;
        }
    }

    fn end_sequence(&mut self) {
        if let Self::Running { skip_rasl } = *self {
            *self = Self::AfterEos { skip_rasl };
        }
    }

    fn picture_started(&mut self) {
        *self = match *self {
            Self::FirstIrapSeen => Self::Running { skip_rasl: true },
            Self::AfterEos { skip_rasl } => Self::Running { skip_rasl },
            state => state,
        };
    }
}

/// H.265 decoder of Annex B access units or NAL units into [`Picture`]s in output order.
///
/// A failed call abandons the picture it was decoding (what was decoded is still output)
/// and leaves the decoder usable for the next access unit.
#[derive(Debug)]
pub struct Decoder {
    /// The RBSP of the NAL unit being decoded, kept beside the context that reads it.
    rbsp: BudgetVec<u8>,
    ctx: Context,
}

/// Everything but the RBSP buffer: parameter sets, DPB, current picture and its state.
// Keep the measured field order on 64-bit targets.
#[derive(Debug)]
#[cfg_attr(target_pointer_width = "64", repr(C))]
struct Context {
    /// The timestamp the next picture started takes.
    pending_pts: Option<i64>,
    /// The picture the last [`VideoDecoder::receive`] view borrows.
    held: Option<Picture>,
    cur: Option<CurPic>,
    sps: Vec<Option<Shared<Sps>>>,
    pps: Vec<Option<Shared<Pps>>>,
    dpb: DecodedPictures<DpbPic>,
    out: VecDeque<Picture>,
    st: PicState,
    scratch8: Scratch<u8>,
    scratch16: Scratch<u16>,
    pool: Arc<FramePool>,
    /// The pool every stream-sized buffer of this decoder is charged to.
    budget: Budget,
    /// The parameter sets of the last picture started.
    active: Option<Active>,
    /// The SPS of the pictures decoded since the last discontinuity.
    sequence_sps: Option<Shared<Sps>>,
    prev_tid0_poc: i32,
    entry: SequenceEntry,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    /// A decoder with its own pool of the default [`Limits`].
    pub fn new() -> Self {
        #[expect(
            clippy::expect_used,
            reason = "the default limit covers the pool itself"
        )]
        Self::with_limits(Limits::default()).expect("default storage budget")
    }

    /// A decoder with its own pool of `limits.live_storage_bytes`.
    ///
    /// # Errors
    ///
    /// [`DecodeError::Budget`] when the limit is below the pool's own charge.
    pub fn with_limits(limits: Limits) -> Result<Self> {
        Ok(Self::new_in(&Budget::new(limits.live_storage_bytes)?))
    }

    /// A decoder charging every stream-sized buffer to the caller's pool.
    pub fn new_in(budget: &Budget) -> Self {
        Decoder {
            rbsp: BudgetVec::new(budget),
            ctx: Context::new(budget),
        }
    }

    /// Decode one Annex B access unit; the picture it carries takes the opaque `pts`.
    /// The picture is complete when the call returns; it is output once the decoded
    /// picture buffer's reorder rules release it (see [`Decoder::receive`]).
    ///
    /// # Errors
    ///
    /// The first error of a NAL unit of the access unit; the later units are not decoded.
    pub fn send(&mut self, au: &[u8], pts: Option<i64>) -> Result<()> {
        self.ctx.pending_pts = pts;
        let decoded = AnnexBUnits::new(au).try_for_each(|nal| self.decode_nal(nal));
        let finished = self.ctx.finish_picture();
        decoded.and(finished)
    }

    /// Decode one NAL unit without start code. The supplied timestamp applies to a
    /// picture started by this unit. A picture is complete when the next one starts,
    /// at an end of sequence or bitstream unit, or on [`Decoder::flush`].
    ///
    /// # Errors
    ///
    /// When the unit is invalid, unsupported, refers to a missing parameter set, or its
    /// storage does not fit the budget.
    pub fn send_nal(&mut self, nalu: &[u8], pts: Option<i64>) -> Result<()> {
        self.ctx.pending_pts = pts;
        self.decode_nal(nalu)
    }

    /// Pop the next picture in output order, if one is ready.
    pub fn receive(&mut self) -> Option<Picture> {
        self.ctx.out.pop_front()
    }

    /// End of stream: complete the current picture and output every remaining one. Units
    /// sent afterwards find no earlier picture to refer to, so decoding resumes at the
    /// next random access point.
    /// A picture that cannot be stored is discarded and the decoded picture buffer still drains.
    pub fn flush(&mut self) {
        self.ctx.flush();
    }

    /// Discontinuity: drop the decoded picture buffer, the pictures not yet received and
    /// any partially decoded picture. Parameter sets are kept.
    pub fn reset(&mut self) {
        self.ctx.reset();
    }

    fn decode_nal(&mut self, nalu: &[u8]) -> Result<()> {
        let Some(h) = NalHeader::parse(nalu) else {
            return Ok(());
        };
        if h.nuh_layer_id > 0 {
            return Ok(());
        }
        match h.nal_unit_type {
            hevc::EOS | hevc::EOB => {
                // The sequence ends even when its last picture cannot be stored.
                let finished = self.ctx.finish_picture();
                self.ctx.entry.end_sequence();
                finished?;
            }
            t if hevc::is_slice(t) || matches!(t, hevc::VPS | hevc::SPS | hevc::PPS) => {
                nal::unescape_rbsp(nalu, &mut self.rbsp)?;
                self.ctx.decode_rbsp(&self.rbsp, h)?;
            }
            _ => {}
        }
        Ok(())
    }
}

impl Context {
    fn new(budget: &Budget) -> Self {
        Context {
            sps: (0..ps::MAX_SPS).map(|_| None).collect(),
            pps: (0..ps::MAX_PPS).map(|_| None).collect(),
            active: None,
            sequence_sps: None,
            dpb: DecodedPictures::new(budget),
            out: VecDeque::new(),
            held: None,
            cur: None,
            st: PicState::new(budget),
            scratch8: Scratch::new(budget),
            scratch16: Scratch::new(budget),
            pool: Arc::default(),
            budget: budget.clone(),
            prev_tid0_poc: 0,
            entry: SequenceEntry::AwaitingIrap,
            pending_pts: None,
        }
    }

    fn flush(&mut self) {
        // Drain stored pictures even if storing the partial picture failed.
        let _finish = self.finish_picture();
        self.dpb.flush(output(&mut self.out));
        // Nothing is left to refer to: the stream is joined again at its next IRAP.
        self.sequence_sps = None;
        self.entry = SequenceEntry::AwaitingIrap;
    }

    fn reset(&mut self) {
        self.cur = None;
        self.dpb.discard(|_| {});
        self.out.clear();
        self.sequence_sps = None;
        self.entry = SequenceEntry::AwaitingIrap;
    }

    fn decode_rbsp(&mut self, rbsp: &[u8], h: NalHeader) -> Result<()> {
        match h.nal_unit_type {
            // Nothing of the VPS is used; it is still refused when cut short.
            hevc::VPS => ps::parse_vps(rbsp)?,
            hevc::SPS => {
                let s = ps::parse_sps(rbsp)?;
                let id = s.id as usize;
                self.sps[id] = Some(Arc::new(Charged::boxed(&self.budget, s)?));
            }
            hevc::PPS => {
                let p = ps::parse_pps(rbsp)?;
                let id = p.id as usize;
                self.pps[id] = Some(Arc::new(Charged::boxed(&self.budget, p)?));
            }
            _ => self.decode_slice_nal(rbsp, h)?,
        }
        Ok(())
    }

    fn decode_slice_nal(&mut self, rbsp: &[u8], h: NalHeader) -> Result<()> {
        let t = h.nal_unit_type;
        let (first, pps_id) = slice::peek_pps_id(rbsp, t)?;
        if first && self.cur.is_some() {
            self.finish_picture()?;
        }
        if first {
            // RASL pictures associated with an IRAP with NoRaslOutputFlag = 1 are not decoded.
            if hevc::is_irap(t) {
                self.entry.observe_irap(t);
            } else if matches!(self.entry, SequenceEntry::AwaitingIrap) {
                return Ok(());
            }
            if hevc::is_rasl(t) && self.entry.suppresses_rasl() {
                return Ok(());
            }
        } else if self.cur.is_none() {
            // Continuation of a skipped (or lost) picture.
            return Ok(());
        }
        let sh = match &self.cur {
            Some(cur) if !first => cur.next_segment(rbsp, h, pps_id)?,
            _ => {
                let active = self.activate(pps_id)?;
                let sh = slice::parse_slice_header(rbsp, t, h.temporal_id, &active, None)?;
                self.start_picture(&sh, h, active)?;
                sh
            }
        };
        self.st.reserve_slice()?;
        let Some(cur) = self.cur.as_mut() else {
            return Ok(());
        };
        let dpb: Vec<View<'_, DpbPic>> = self.dpb.entries().collect();
        let (lists, slice_idx) = cur.admit(&sh, &dpb, &mut self.st.slices)?;
        let active = &cur.active;
        let poc = cur.poc;
        match &mut cur.frame {
            AnyFrame::U8(f) => decode_slice_generic::<u8>(
                active,
                &sh,
                f,
                &mut self.st,
                &dpb,
                &lists,
                &mut self.scratch8,
                rbsp,
                slice_idx,
                poc,
            ),
            AnyFrame::U16(f) => decode_slice_generic::<u16>(
                active,
                &sh,
                f,
                &mut self.st,
                &dpb,
                &lists,
                &mut self.scratch16,
                rbsp,
                slice_idx,
                poc,
            ),
        }
    }

    /// PPS `pps_id` and the SPS it refers to as the parameter sets of a picture.
    fn activate(&mut self, pps_id: u8) -> Result<Active> {
        let pps = self.pps[pps_id as usize]
            .as_ref()
            .ok_or(DecodeError::Invalid("PPS"))?;
        let sps = self.sps[pps.sps_id as usize]
            .as_ref()
            .ok_or(DecodeError::Invalid("SPS"))?;
        if let Some(active) = &self.active
            && Arc::ptr_eq(active.sps(), sps)
            && Arc::ptr_eq(active.pps(), pps)
        {
            return Ok(active.clone());
        }
        let (sps, pps) = (sps.clone(), pps.clone());
        // Release the previous layout before the new one is charged.
        self.active = None;
        let active = Active::new(sps, pps, &self.budget)?;
        Ok(self.active.insert(active).clone())
    }

    /// Starts the picture whose first slice segment header is `sh`: its order count,
    /// reference marking, the output the buffer owes before it, its storage and its
    /// references. The order count state (prevTid0Pic, first picture, end of sequence)
    /// changes only once the picture has started.
    fn start_picture(&mut self, sh: &SliceHeader, h: NalHeader, active: Active) -> Result<()> {
        let t = h.nal_unit_type;
        let irap = hevc::is_irap(t);
        // Only an IRAP picture that starts a coded video sequence activates another SPS
        // (7.4.2.4.2), so the stored pictures a picture refers to have its geometry. A CRA
        // picture that does is handled as a BLA picture (HandleCraAsBlaFlag, 8.1.3).
        let sps = active.sps();
        if let Some(sequence) = &self.sequence_sps
            && !Arc::ptr_eq(sequence, sps)
            && ***sequence != ***sps
        {
            if !irap {
                return Err(DecodeError::Invalid(
                    "SPS changed within a coded video sequence",
                ));
            }
            self.entry.begin_sequence();
        }
        let irap_no_rasl_output = irap && self.entry.suppresses_rasl();
        let poc = self.picture_order_count(&sps, sh, irap)?;
        let max_lsb = 1i32 << sps.log2_max_poc_lsb;
        let rps = if hevc::is_idr(t) {
            Rps::default()
        } else {
            Rps::new(sh, poc, max_lsb)?
        };
        if irap_no_rasl_output {
            self.dpb.mark_unused();
        }
        let found = self.mark_references(&rps, max_lsb);
        let info = Arc::new(OutInfo::new(&sps));
        // C.5.2.2 output and removal of pictures before decoding the current picture.
        self.dpb.hevc_remove(
            HevcPicture {
                irap_no_rasl_output,
                cra: t == hevc::CRA,
                first: self.entry.is_first_picture(),
                no_output_of_prior_pics: sh.no_output_of_prior_pics,
            },
            limits(&sps),
            output(&mut self.out),
        );
        // The current picture's storage is charged once the removal above has freed what it
        // can (into the frame pool), and before the missing references and the POC state:
        // the buffer's room for the references generated below and the picture first.
        self.dpb
            .try_reserve(rps.st_before.len() + rps.st_after.len() + rps.lt_curr.len() + 1)?;
        let frame = self.take_frame(&sps)?;
        let (w, hgt) = (sps.width as usize, sps.height as usize);
        let col = ColMotion::try_new(&self.budget, w, hgt)?;
        self.st
            .reset(w, hgt, sps.pic_size_ctb() as usize, sps.pic_h_ctb as usize)?;
        let [st_before, st_after, lt_curr] = self.current_references(&sps, &rps, &found, &info)?;
        // Commit the POC and IRAP state.
        if h.temporal_id == 0
            && !hevc::is_rasl(t)
            && !hevc::is_radl(t)
            && !hevc::is_sub_layer_non_ref(t)
        {
            self.prev_tid0_poc = poc;
        }
        self.entry.picture_started();
        self.sequence_sps = Some(active.sps().clone());
        self.cur = Some(CurPic {
            frame,
            poc,
            active,
            last_segment_ts: 0,
            output: sh.pic_output_flag,
            pts: self.pending_pts.take(),
            prev_sh: None,
            st_before,
            st_after,
            lt_curr,
            info,
            col,
        });
        Ok(())
    }

    /// PicOrderCntVal of a picture starting with `sh` (8.3.1).
    fn picture_order_count(&self, sps: &Sps, sh: &SliceHeader, irap: bool) -> Result<i32> {
        let lsb = sh.poc_lsb as i32;
        if irap && self.entry.suppresses_rasl() {
            return Ok(lsb);
        }
        order_count_after(self.prev_tid0_poc, lsb, 1 << sps.log2_max_poc_lsb)
    }

    /// Marks the stored pictures the reference picture set names as long-term or keeps
    /// them short-term, and every other one unused for reference (8.3.2). Returns which
    /// entries of `rps.st_before`, `rps.st_after` and `rps.lt_curr` were found.
    fn mark_references(&mut self, rps: &Rps, max_lsb: i32) -> [Vec<bool>; 3] {
        let mut keep = vec![false; self.dpb.len()];
        let long_term = |d: &View<'_, DpbPic>, &(p, msb): &(i32, bool)| {
            d.is_reference() && names_long_term(d, p, msb, max_lsb)
        };
        let lt_curr = keep_named(&self.dpb, &mut keep, &rps.lt_curr, long_term);
        keep_named(&self.dpb, &mut keep, &rps.lt_foll, long_term);
        for (keep, mut d) in keep.iter().zip(self.dpb.entries_mut()) {
            if *keep {
                d.set_marking(None, Marking::LongTerm);
            }
        }
        let short_term = |d: &View<'_, DpbPic>, &p: &i32| {
            d.marking(Parity::Top) == Marking::ShortTerm && d.poc() == p
        };
        let st_before = keep_named(&self.dpb, &mut keep, &rps.st_before, short_term);
        let st_after = keep_named(&self.dpb, &mut keep, &rps.st_after, short_term);
        keep_named(&self.dpb, &mut keep, &rps.st_foll, short_term);
        for (keep, mut d) in keep.iter().zip(self.dpb.entries_mut()) {
            if !*keep {
                d.set_marking(None, Marking::Unused);
            }
        }
        [st_before, st_after, lt_curr]
    }

    /// A frame for the current picture, from the pool or newly charged, with the SAO band
    /// buffer of its sample type sized for it.
    fn take_frame(&mut self, sps: &Sps) -> Result<AnyFrame> {
        let (w, h) = (sps.width as usize, sps.height as usize);
        let ctb = sps.ctb_size as usize;
        Ok(if sps.high_bit_depth() {
            let frame = match self.pool.take(w, h) {
                Some(f) => f,
                None => Frame::try_new(&self.budget, w, h, 0)?,
            };
            prepare_band(&mut self.scratch16, w, ctb, &self.budget)?;
            AnyFrame::U16(frame)
        } else {
            let frame = match self.pool.take(w, h) {
                Some(f) => f,
                None => Frame::try_new(&self.budget, w, h, 0)?,
            };
            prepare_band(&mut self.scratch8, w, ctb, &self.budget)?;
            AnyFrame::U8(frame)
        })
    }

    /// The buffer positions of RefPicSetStCurrBefore, StCurrAfter and LtCurr. A reference
    /// `mark_references` did not find, or that is no longer stored, is generated (8.3.3,
    /// also for lost pictures).
    fn current_references(
        &mut self,
        sps: &Sps,
        rps: &Rps,
        [st_before_found, st_after_found, lt_curr_found]: &[Vec<bool>; 3],
        info: &Arc<OutInfo>,
    ) -> Result<[Vec<usize>; 3]> {
        let max_lsb = 1i32 << sps.log2_max_poc_lsb;
        // Positions found before the picture was charged may have moved; look up again.
        let resolve = |dpb: &DecodedPictures<DpbPic>, p: i32| {
            position(dpb, |d| d.is_reference() && d.poc() == p)
        };
        let mut short_term = |pocs: &[i32], found: &[bool]| {
            let mut positions = Vec::new();
            for (&p, &found) in pocs.iter().zip(found) {
                positions.push(match resolve(&self.dpb, p) {
                    Some(i) if found => i,
                    _ => self.generate_missing(sps, p, Marking::ShortTerm, info.clone())?,
                });
            }
            Ok::<_, DecodeError>(positions)
        };
        let st_before = short_term(&rps.st_before, st_before_found)?;
        let st_after = short_term(&rps.st_after, st_after_found)?;
        let mut lt_curr = Vec::new();
        for (&(p, msb), &found) in rps.lt_curr.iter().zip(lt_curr_found) {
            let stored = if found {
                position(&self.dpb, |d| {
                    d.marking(Parity::Top) == Marking::LongTerm
                        && names_long_term(d, p, msb, max_lsb)
                })
            } else {
                None
            };
            let i = match stored {
                Some(i) => i,
                None => self.generate_missing(sps, p, Marking::LongTerm, info.clone())?,
            };
            lt_curr.push(i);
        }
        Ok([st_before, st_after, lt_curr])
    }

    /// Stores a generated reference picture (8.3.3), not needed for output, and returns
    /// its position in the buffer. The caller has reserved its room.
    fn generate_missing(
        &mut self,
        sps: &Sps,
        poc: i32,
        marking: Marking,
        info: Arc<OutInfo>,
    ) -> Result<usize> {
        let (w, h) = (sps.width as usize, sps.height as usize);
        let frame = if sps.high_bit_depth() {
            AnyFrame::U16(Frame::try_new(
                &self.budget,
                w,
                h,
                1u16 << (sps.bit_depth_luma - 1),
            )?)
        } else {
            AnyFrame::U8(Frame::try_new(&self.budget, w, h, 128u8)?)
        };
        let picture = DpbPic {
            frame: frame.share(&self.pool),
            col: Arc::new(ColMotion::try_new(&self.budget, w, h)?),
            pts: None,
            info,
        };
        let stored = NewPicture {
            poc,
            output: false,
            marking,
            field: None,
            hold: false,
        };
        self.dpb
            .store(stored, picture)
            .map_err(|refused| refused.error)?;
        Ok(self.dpb.len() - 1)
    }

    fn finish_picture(&mut self) -> Result<()> {
        let Some(mut cur) = self.cur.take() else {
            return Ok(());
        };
        let active = &cur.active;
        let (sps, pps, layout) = (active.sps(), active.pps(), active.layout());
        // In-loop filters (8.7) for the CTB rows not yet filtered during decoding.
        match &mut cur.frame {
            AnyFrame::U8(f) => {
                let Scratch { band, saved, .. } = &mut self.scratch8;
                filter_ready(f, &mut self.st, sps, pps, layout, band, saved, true);
            }
            AnyFrame::U16(f) => {
                let Scratch { band, saved, .. } = &mut self.scratch16;
                filter_ready(f, &mut self.st, sps, pps, layout, band, saved, true);
            }
        }
        // Collocated motion storage (16x16 granularity): the motion of each block's
        // top-left 4x4 unit, with the order counts of the slice of the block's CTB.
        let st = &self.st;
        // 1, 2 or 4 blocks to a CTB side (log2_ctb is 4 to 6).
        let ctb_blocks = 1 << (sps.log2_ctb - 4);
        let w16 = cur.col.w16;
        for (y, row) in cur.col.data.chunks_exact_mut(w16).enumerate() {
            let motion = &st.motion[y * 4 * st.w4..];
            let ctb_row = (y >> (sps.log2_ctb - 4)) * sps.pic_w_ctb as usize;
            for (cx, blocks) in row.chunks_mut(ctb_blocks).enumerate() {
                let ctb = ctb_row + cx;
                // A CTB no slice of this picture decoded holds an earlier picture's motion.
                if st.ctb_slice_addr[ctb].is_none() {
                    continue;
                }
                let Some(si) = st.slices.get(st.ctb_slice_idx[ctb] as usize) else {
                    continue;
                };
                for (x, out) in (cx * ctb_blocks..).zip(blocks) {
                    let m = motion[x * 4];
                    if !m.is_inter() {
                        continue;
                    }
                    let mut c = ColMv::default();
                    c.mv = m.mv;
                    for l in 0..2 {
                        if m.ref_idx[l] >= 0 {
                            let index = m.ref_idx[l] as usize;
                            c.set_reference(l, si.ref_poc[l][index], si.ref_lt[l][index]);
                        }
                    }
                    *out = c;
                }
            }
        }
        let col = Arc::new(cur.col);

        // C.3.4 and C.5.2.3: marking, storage and additional bumping, in the room
        // `start_picture` reserved.
        let picture = DpbPic {
            frame: cur.frame.share(&self.pool),
            col,
            pts: cur.pts,
            info: cur.info,
        };
        self.dpb
            .hevc_store(
                cur.poc,
                cur.output,
                picture,
                limits(&sps),
                output(&mut self.out),
            )
            .map_err(|refused| refused.error)?;
        Ok(())
    }
}

/// PicOrderCntVal (8-1, 8-2) of a picture with `lsb` after prevTid0Pic's `prev`. The
/// value is formed in 64 bits and refused outside -2^31..2^31-1, the range 8.3.1 gives it.
fn order_count_after(prev: i32, lsb: i32, max_lsb: i32) -> Result<i32> {
    let prev_lsb = prev & (max_lsb - 1);
    let prev_msb = i64::from(prev - prev_lsb);
    let msb = if lsb < prev_lsb && prev_lsb - lsb >= max_lsb / 2 {
        prev_msb + i64::from(max_lsb)
    } else if lsb > prev_lsb && lsb - prev_lsb > max_lsb / 2 {
        prev_msb - i64::from(max_lsb)
    } else {
        prev_msb
    };
    i32::try_from(msb + i64::from(lsb)).map_err(|_| DecodeError::Invalid("PicOrderCntVal"))
}

/// The order counts of a picture's reference picture set (8.3.2); long-term entries
/// carry whether they name the full order count or only its LSBs.
#[derive(Debug, Default)]
struct Rps {
    st_before: Vec<i32>,
    st_after: Vec<i32>,
    st_foll: Vec<i32>,
    lt_curr: Vec<(i32, bool)>,
    lt_foll: Vec<(i32, bool)>,
}

impl Rps {
    /// The set of a non-IDR picture of order count `poc` starting with `sh` (8-5). Each
    /// order count is formed in 64 bits; one outside PicOrderCntVal's range (8.3.1) can
    /// name no picture and is refused.
    fn new(sh: &SliceHeader, poc: i32, max_lsb: i32) -> Result<Self> {
        let order_count = |value: i64| {
            i32::try_from(value).map_err(|_| DecodeError::Invalid("reference order count"))
        };
        let mut rps = Rps::default();
        let st = &sh.st_rps;
        for i in 0..st.num_delta_pocs() {
            let p = order_count(i64::from(poc) + i64::from(st.delta_poc[i]))?;
            match (st.used[i], i < usize::from(st.num_negative)) {
                (false, _) => rps.st_foll.push(p),
                (true, true) => rps.st_before.push(p),
                (true, false) => rps.st_after.push(p),
            }
        }
        for lt in sh.long_term() {
            let mut p = i64::from(lt.poc_lsb);
            if lt.msb_present {
                p += i64::from(poc)
                    - i64::from(lt.delta_poc_msb_cycle) * i64::from(max_lsb)
                    - i64::from(poc & (max_lsb - 1));
            }
            let entry = (order_count(p)?, lt.msb_present);
            if lt.used_by_curr {
                rps.lt_curr.push(entry);
            } else {
                rps.lt_foll.push(entry);
            }
        }
        Ok(rps)
    }
}

/// A long-term entry names a stored picture by its order count, or by its LSBs when the
/// MSBs are not present.
fn names_long_term(d: &View<'_, DpbPic>, poc: i32, msb: bool, max_lsb: i32) -> bool {
    if msb {
        d.poc() == poc
    } else {
        (d.poc() & (max_lsb - 1)) == poc
    }
}

/// The reference picture lists of a P or B slice (8.3.4), as buffer positions, and the
/// order counts and long-term flags of their entries in `info`.
fn ref_pic_lists(
    cur: &CurPic,
    sh: &SliceHeader,
    dpb: &[View<'_, DpbPic>],
    info: &mut SliceInfo,
) -> Result<[[Option<usize>; 16]; 2]> {
    let mut lists = [[None; 16]; 2];
    if sh.slice_type == SliceType::I {
        return Ok(lists);
    }
    // Every slice segment header of a picture carries the picture's reference picture set
    // (7.4.7.1). The header checked its list entries against its own count, which must be
    // the count of the picture's lists; that count is not zero for a P or B slice.
    let total = cur.st_before.len() + cur.st_after.len() + cur.lt_curr.len();
    if sh.num_pic_total_curr() as usize != total {
        return Err(DecodeError::Invalid(
            "NumPicTotalCurr changed within a picture",
        ));
    }
    let mut temp: Vec<(usize, bool)> = Vec::with_capacity(32);
    for l in 0..(if sh.slice_type == SliceType::B { 2 } else { 1 }) {
        temp.clear();
        let n = (sh.num_ref_idx[l] as usize).max(total);
        let (a, b) = if l == 0 {
            (&cur.st_before, &cur.st_after)
        } else {
            (&cur.st_after, &cur.st_before)
        };
        while temp.len() < n {
            for &i in a {
                if temp.len() < n {
                    temp.push((i, false));
                }
            }
            for &i in b {
                if temp.len() < n {
                    temp.push((i, false));
                }
            }
            for &i in &cur.lt_curr {
                if temp.len() < n {
                    temp.push((i, true));
                }
            }
        }
        for r in 0..sh.num_ref_idx[l] as usize {
            let entry = sh.list_entry[l]
                .as_ref()
                .map_or(r, |entries| usize::from(entries[r]));
            let (i, lt) = temp[entry];
            lists[l][r] = Some(i);
            info.ref_poc[l][r] = dpb[i].poc();
            info.ref_lt[l][r] = lt;
        }
    }
    Ok(lists)
}

/// The output limits of the highest temporal sub-layer of `sps` (C.5.2.2).
fn limits(sps: &Sps) -> HevcLimits {
    let highest = sps.max_sub_layers_minus1 as usize;
    HevcLimits::from_sps(
        sps.max_dec_pic_buffering[highest] - 1,
        sps.max_num_reorder[highest],
        sps.max_latency_increase_plus1[highest],
    )
}

/// Queues the pictures the buffer outputs. A picture that leaves is dropped, and its
/// frame returns to the pool once no output picture shows it.
fn output(out: &mut VecDeque<Picture>) -> impl FnMut(Leave<'_, DpbPic>) + '_ {
    |leave| {
        if let Leave::Output { poc, picture } = leave {
            out.extend(picture.info.picture(poc, &picture.frame, picture.pts));
        }
    }
}

/// Whether each of `entries` names a stored picture, by `names`; the first such picture
/// is marked in `keep`.
fn keep_named<E>(
    dpb: &DecodedPictures<DpbPic>,
    keep: &mut [bool],
    entries: &[E],
    names: impl Fn(&View<'_, DpbPic>, &E) -> bool,
) -> Vec<bool> {
    let mut find = |entry| {
        let found = position(dpb, |d| names(d, entry));
        if let Some(i) = found {
            keep[i] = true;
        }
        found.is_some()
    };
    entries.iter().map(&mut find).collect()
}

/// The position of the first stored picture `found` accepts.
fn position(
    dpb: &DecodedPictures<DpbPic>,
    found: impl Fn(&View<'_, DpbPic>) -> bool,
) -> Option<usize> {
    dpb.entries().position(|d| found(&d))
}

/// Run the in-loop filters (8.7) on every CTB row that is ready, in order; `all`
/// processes every remaining row (end of picture). Filtering a row soon after decoding
/// keeps it in cache.
///
/// Deblocking (8.7.2) and SAO (8.7.3) run in CTB-row bands, equivalent to the
/// picture-level order of 8.7.1 because each band's deblocked samples are final once the
/// next band's top horizontal edge has been filtered. Deblocking of band r needs bands r
/// and r+1 decoded (band r+1 intra-predicts from unfiltered samples of band r); SAO of
/// band r needs band r+1 deblocked (its first lines are SAO neighbours, and the edge at
/// its top modifies band r) and reads deblocked samples from a band buffer holding the
/// band plus the (saved, pre-SAO) row above and the row below.
pub(crate) fn filter_ready<P: Pixel>(
    f: &mut Frame<P>,
    st: &mut PicState,
    sps: &Sps,
    pps: &Pps,
    layout: &Layout,
    band: &mut Option<Frame<P>>,
    saved: &mut [BudgetVec<P>; 3],
    all: bool,
) {
    let nb = sps.pic_h_ctb as usize;
    let wc = sps.pic_w_ctb as usize;
    let ctb = sps.ctb_size as usize;
    let done = |st: &PicState, r: usize| r >= nb || st.row_done[r] as usize >= wc;
    loop {
        let r = st.filt_next;
        if r < nb && (all || (done(st, r) && done(st, r + 1))) {
            if st.any_deblock {
                let offs = deblock::Offsets::new(st, sps);
                deblock::deblock_band(f, st, sps, pps, &offs, r * ctb, (r + 1) * ctb);
            }
            st.filt_next += 1;
            continue;
        }
        let rr = st.sao_next;
        if rr < st.filt_next && (rr + 1 < st.filt_next || st.filt_next == nb) {
            sao_row(f, st, sps, pps, layout, band, saved, rr);
            st.sao_next += 1;
            continue;
        }
        break;
    }
}

/// SAO of CTB row rr. The band buffer receives the deblocked rows of the band plus the
/// saved last line of the previous band and the first line of the next one.
fn sao_row<P: Pixel>(
    f: &mut Frame<P>,
    st: &PicState,
    sps: &Sps,
    pps: &Pps,
    layout: &Layout,
    band: &mut Option<Frame<P>>,
    saved: &mut [BudgetVec<P>; 3],
    rr: usize,
) {
    let ctb = sps.ctb_size as usize;
    let wc = sps.pic_w_ctb as usize;
    // `prepare_band` sized the band and the saved lines when the picture started.
    let Some(band) = band.as_mut() else {
        return;
    };
    let any_sao = st.sao[rr * wc..(rr + 1) * wc]
        .iter()
        .any(|s| s.kind != [SaoKind::Off; 3]);
    let mut y0s = [0i32; 3];
    for c in 0..3 {
        let cs = if c == 0 { ctb } else { ctb / 2 };
        let pl = &f.planes[c];
        let (pw, ph, ps) = (pl.width, pl.height, pl.stride);
        let cy0 = rr * cs;
        let cy1 = (cy0 + cs).min(ph);
        if !any_sao {
            // Only the line the next band's SAO reads above itself is needed.
            saved[c][..pw].copy_from_slice(&pl.data[(cy1 - 1) * ps..(cy1 - 1) * ps + pw]);
            continue;
        }
        let bp = &mut band.planes[c];
        let bs = bp.stride;
        if cy0 > 0 {
            bp.data[..pw].copy_from_slice(&saved[c][..pw]);
        }
        let last = if cy1 < ph { cy1 + 1 } else { cy1 };
        for y in cy0..last {
            let br = (y + 1 - cy0) * bs;
            bp.data[br..br + pw].copy_from_slice(&pl.data[y * ps..y * ps + pw]);
        }
        let lr = (cy1 - cy0) * bs;
        saved[c][..pw].copy_from_slice(&bp.data[lr..lr + pw]);
        y0s[c] = cy0 as i32 - 1;
    }
    if any_sao {
        sao::sao_band(f, band, y0s, st, sps, pps, layout, rr as i32);
    }
}

/// Size the SAO band buffer and the saved lines of `sc` for pictures `w` luma samples
/// wide with `ctb`-sample CTBs. They are kept while the geometry stays the same.
fn prepare_band<P: Pixel>(
    sc: &mut Scratch<P>,
    w: usize,
    ctb: usize,
    budget: &Budget,
) -> Result<()> {
    if sc
        .band
        .as_ref()
        .is_some_and(|b| b.planes[0].width == w && b.planes[0].height == ctb + 2)
    {
        return Ok(());
    }
    // Release the old buffers before the new ones are charged.
    sc.band = None;
    sc.saved = core::array::from_fn(|_| BudgetVec::new(budget));
    let chroma = (w / 2, ctb / 2 + 2);
    sc.band = Some(Frame::with_planes(
        budget,
        [(w, ctb + 2), chroma, chroma],
        P::default(),
    )?);
    for (saved, pw) in sc.saved.iter_mut().zip([w, w / 2, w / 2]) {
        *saved = BudgetVec::try_filled(budget, P::default(), pw)?;
    }
    Ok(())
}

fn decode_slice_generic<P: Pixel>(
    active: &Active,
    sh: &SliceHeader,
    frame: &mut Frame<P>,
    st: &mut PicState,
    dpb: &[View<'_, DpbPic>],
    lists: &[[Option<usize>; 16]; 2],
    sc: &mut Scratch<P>,
    rbsp: &[u8],
    slice_idx: u16,
    poc: i32,
) -> Result<()> {
    let empty = RefEntry {
        frame: None,
        poc: i32::MIN,
        lt: false,
    };
    let mut refs = RefLists {
        list: [[empty; 16]; 2],
        num: [0, 0],
        col: None,
        col_poc: 0,
        no_backward_pred: true,
    };
    let si = &st.slices[slice_idx as usize];
    for l in 0..2 {
        refs.num[l] = sh.num_ref_idx[l] as usize;
        for r in 0..refs.num[l] {
            if let Some(i) = lists[l][r] {
                let d = &dpb[i];
                refs.list[l][r] = RefEntry {
                    frame: P::view(&d.picture().frame),
                    poc: d.poc(),
                    lt: si.ref_lt[l][r],
                };
                if d.poc() > poc {
                    refs.no_backward_pred = false;
                }
            }
        }
    }
    if sh.temporal_mvp && sh.slice_type != SliceType::I {
        let l = if sh.slice_type == SliceType::B && !sh.collocated_from_l0 {
            1
        } else {
            0
        };
        if let Some(i) = lists[l][sh.collocated_ref_idx as usize] {
            refs.col = Some(&dpb[i].picture().col);
            refs.col_poc = dpb[i].poc();
        }
    }
    let mut dec = SliceDecoder::new(active, sh, frame, st, &refs, sc, rbsp, slice_idx, poc)?;
    dec.decode()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_order_count_must_fit_32_bits() {
        assert_eq!(order_count_after(0, 3, 16), Ok(3));
        assert_eq!(order_count_after(14, 1, 16), Ok(17));
        assert_eq!(order_count_after(17, 14, 16), Ok(14));
        let refused = Err(DecodeError::Invalid("PicOrderCntVal"));
        assert_eq!(order_count_after(i32::MAX - 3, 0, 16), refused);
        assert_eq!(order_count_after(i32::MIN, 15, 16), refused);
    }
}
