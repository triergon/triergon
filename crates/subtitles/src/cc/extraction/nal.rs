//! The picture output of H.264 and HEVC decoding as far as captions go: which
//! pictures' caption bytes become frames, in which order and with which times.
//!
//! Each access unit (one packet) is one picture, or one field of a field pair.
//! Its slice header and parameter sets drive [`DecodedPictures`], the picture
//! output model of ITU-T H.264 Annex C.4 and H.265 Annex C.5.2, with the steps
//! that reproduce the reference's output where it was observed to differ; the
//! picture's caption bytes are its payload. Captions come from
//! `user_data_registered_itu_t_t35` messages of H.264 SEI and HEVC prefix SEI
//! NAL units; the reference takes none from HEVC suffix SEI. Each observed rule
//! names the `subtitle-cc` corpus case that shows it. The output rules of each
//! codec are in [`avc`] and [`hevc`].
//!
//! **Times.** A frame keeps its packet's PTS. It lasts its packet's duration
//! when the container gives one above 0; otherwise the frame period of its
//! SPS's VUI timing (H.264 frames: two ticks; H.264 fields and HEVC: one tick),
//! truncated to the time base, or 0 when that period is 1/1000 s or less
//! (`h264-vui-fast-ts`); without VUI timing, the duration estimated from the
//! times of the first packets ([`RateEstimate`]: 21 times, or 41 in a time
//! base coarser than 1/2000 s; a common divisor of their steps, else the frame
//! rate whose grid they fit best, one tick with fewer than three;
//! `h264-estimate-ts`, `h264-rate-*-ts`). A packet's time is its DTS, else its
//! PTS. In H.264 without a bitstream restriction, once the start hold's depth
//! rises from 0 to 1 (by an order count step or a B picture in order or one
//! below), the packets after it until the hold ends give the estimate no time
//! when their DTS is absent or equals their PTS, but for those of B pictures;
//! a rise above 1 ends the run (`h264-rate-jump-ts`, `h264-rate-pts-b-ts`,
//! `h264-rate-pts-run-ts`). Frames that need the estimate wait, with those
//! after them, until it has its times, 5,000,000 bytes of packets have been
//! read or the stream ends; without any time it is one tick
//! (`h264-untimed-ts`, `h264-untimed-far-ts`, `h264-untimed-bytes-ts`).
//!
//! H.264 in length-prefixed framing without packet durations or VUI timing
//! (Matroska) takes the presentation times of the packets after the first
//! picture output, in presentation order ([`Shown`]); until that estimate is
//! settled each frame lasts 0, or one tick in a time base coarser than
//! 1/1000 s, and at least one picture waits in the buffer (`h264-nodur-mkv`,
//! `h264-nodur-fine-mkv`, `h264-nodur-coarse-mkv`). Not reproduced: start
//! holds displaced by three or more pictures settle 1 to 5 packets later in
//! the reference, a second B picture dropped as late adds a packet, and at
//! ticks between 1 and 2 ms the reference picks a multiple of a 10 fps rate.
//!
//! A picture whose parameter sets are missing or invalid is not decoded. The
//! sets come from the access units or, before the first, from the track's
//! decoder configuration record (`avcC`, `hvcC`), as the reference's decoders
//! take the container's extradata.
//!
//! A push or the finish either succeeds or leaves the decoder and its output as
//! they were. A step first reads its access unit, which only adds caption bytes
//! and parameter sets (cut back and put back when the step fails), then
//! reserves all the memory the rest of it can need: room for its pictures, for
//! every picture to leave, and for their frames. Only then does it change the
//! picture buffer and the output, and from there on nothing can fail.

mod avc;
mod hevc;

use super::queue::FrameQueue;
use super::rate::{RateEstimate, Shown};
use super::{VideoPacket, captions::Gathered};
use crate::cc::video;
use crate::cc::video::hevc::Reference;
use crate::cc::video::nal::{
    Codec, Framing, SEI_RECOVERY_POINT, SEI_USER_DATA_REGISTERED, Timing, configuration_units,
    is_sei, nal_type, nal_units, payload, sei_messages,
};
use avc::{AvcState, BWindow};
use hevc::HevcState;
use triergon_bitstream::{BitSource, Rbsp};
use triergon_core::{Budget, BudgetVec, Result};
use triergon_framing::picture_output::{DecodedPictures, Leave};
use triergon_framing::{avc as avc_kind, hevc as hevc_kind};

/// A picture waiting in the buffer: its times and its caption bytes in the
/// gathered bytes.
#[derive(Clone, Copy, Debug)]
struct Held<Fields = AvcHeld> {
    pts: Option<i64>,
    /// The packet's duration, or the VUI's frame period; `None` for the
    /// estimate from the decode times at output.
    duration: Option<i64>,
    start: usize,
    end: usize,
    fields: Fields,
}

#[derive(Clone, Copy, Debug, Default)]
struct AvcHeld {
    /// The stream had recovered when it was decoded.
    recovered: bool,
    /// H.264: an intra picture decoded before the stream recovered.
    key: bool,
    /// H.264: decoded before recovery, the how-manyth picture above the first
    /// intra picture (0 for none).
    above: u32,
    /// H.264: the stream's first intra picture before recovery.
    first_key: bool,
}

#[derive(Debug)]
struct ClockProgress {
    timing: RateEstimate,
    estimate: Option<i64>,
    holding: bool,
    needs_estimate: bool,
}

#[derive(Debug)]
struct Avc {
    tables: video::avc::Tables,
    output: AvcState,
    shown: Option<Shown>,
    skip: Option<usize>,
}

#[derive(Debug)]
struct Hevc {
    tables: video::hevc::Tables,
    output: HevcState,
    pending: Option<usize>,
    references: BudgetVec<Reference>,
}

#[derive(Debug)]
enum AvcSet {
    Sps(u8, Option<video::avc::Sps>),
    Pps(u8, Option<triergon_framing::avc::AvcPps>),
}

#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "Replaced parameter sets stay in charged rollback storage."
)]
enum HevcSet {
    Sps(video::hevc::ReplacedSps),
    Pps(u8, Option<video::hevc::Pps>),
}

#[derive(Clone, Copy, Debug)]
struct AvcPicture {
    first: video::avc::Slice,
    second: Option<video::avc::Slice>,
}

#[derive(Clone, Copy, Debug)]
struct HevcPicture {
    slice: video::hevc::Slice,
    end_after: bool,
}

#[derive(Debug)]
struct Unit<P> {
    picture: Option<P>,
    start: usize,
    after_end: bool,
    changed_sps: u16,
}

trait Coding: Sized {
    const CODEC: Codec;
    const SETS: [u8; 2];
    type Set;
    type Picture;
    type Fields: Copy + Default + std::fmt::Debug;

    fn new(pool: &Budget) -> Self;
    fn replace(
        &mut self,
        is_sps: bool,
        payload: &[u8],
        changed: &mut u16,
    ) -> Result<Option<Self::Set>>;
    fn restore(&mut self, set: Self::Set);
    fn forget_repeats(&mut self);
    fn read(&mut self, unit: &mut Unit<Self::Picture>, kind: u8, nal: &[u8]) -> Result<()>;
    fn apply(
        decode: &mut Decode<Self>,
        unit: Unit<Self::Picture>,
        packet: VideoPacket<'_>,
        recovery: Option<u32>,
        out: &mut FrameQueue,
    ) -> Option<bool>;
    fn before_finish(_decode: &mut Decode<Self>) {}
    fn finish_output(decode: &mut Decode<Self>, out: &mut FrameQueue);
    fn after_end(&self) -> bool {
        false
    }
    fn changed(&mut self, _sets: u16) {}
    fn pending(&self) -> Option<usize> {
        None
    }
    fn keep_pending(&mut self, _start: usize) {}
    fn shown(&self) -> Option<&Shown> {
        None
    }
    fn choosing(&self) -> bool {
        false
    }
    fn record_kept(&mut self, _fields: Self::Fields, _index: usize) {}
    fn take_skip(&mut self) -> Option<usize> {
        None
    }
}

#[derive(Debug)]
struct Decode<C: Coding> {
    framing: Framing,
    time_base: (u32, u32),
    codec: C,
    pictures: DecodedPictures<Held<C::Fields>>,
    captions: Gathered,
    progress: ClockProgress,
    replaced: BudgetVec<C::Set>,
    leaving: BudgetVec<(i32, Held<C::Fields>)>,
    sei: BudgetVec<u8>,
}

#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "The active state uses inline storage."
)]
#[cfg_attr(target_pointer_width = "64", repr(u64))]
enum Stream {
    Avc(Decode<Avc>),
    Hevc(Decode<Hevc>),
}

/// Access units in decode order.
#[derive(Debug)]
#[cfg_attr(target_pointer_width = "64", repr(C))]
pub(super) struct NalDecode {
    stream: Stream,
    // Preserve the enclosing extractor's field positions when changing codec state.
    #[cfg(target_pointer_width = "64")]
    _padding: [std::mem::MaybeUninit<u64>; 12],
}

impl NalDecode {
    pub(super) fn new(
        pool: &Budget,
        codec: Codec,
        framing: Framing,
        time_base: (u32, u32),
    ) -> Self {
        Self {
            stream: match codec {
                Codec::Avc => Stream::Avc(Decode::new(pool, framing, time_base)),
                Codec::Hevc => Stream::Hevc(Decode::new(pool, framing, time_base)),
            },
            #[cfg(target_pointer_width = "64")]
            _padding: [std::mem::MaybeUninit::uninit(); 12],
        }
    }

    pub(super) fn push(&mut self, packet: VideoPacket<'_>, out: &mut FrameQueue) -> Result<()> {
        match &mut self.stream {
            Stream::Avc(decode) => decode.push(packet, out),
            Stream::Hevc(decode) => decode.push(packet, out),
        }
    }

    pub(super) fn configure(&mut self, record: &[u8]) -> Result<()> {
        match &mut self.stream {
            Stream::Avc(decode) => decode.configure(record),
            Stream::Hevc(decode) => decode.configure(record),
        }
    }

    pub(super) fn finish(&mut self, out: &mut FrameQueue) -> Result<()> {
        match &mut self.stream {
            Stream::Avc(decode) => decode.finish(out),
            Stream::Hevc(decode) => decode.finish(out),
        }
    }
}

impl<C: Coding> Decode<C> {
    fn new(pool: &Budget, framing: Framing, time_base: (u32, u32)) -> Self {
        Self {
            framing,
            time_base,
            codec: C::new(pool),
            pictures: DecodedPictures::new(pool),
            captions: Gathered::new(pool),
            progress: ClockProgress {
                timing: RateEstimate::new(time_base),
                estimate: None,
                holding: false,
                needs_estimate: false,
            },
            replaced: BudgetVec::new(pool),
            leaving: BudgetVec::new(pool),
            sei: BudgetVec::new(pool),
        }
    }

    fn push(&mut self, packet: VideoPacket<'_>, out: &mut FrameQueue) -> Result<()> {
        self.step(|decode| {
            let (unit, recovery) = decode.read(packet.data)?;
            let bytes = decode.captions.bytes.len() - unit.start;
            decode.reserve(bytes, out)?;
            if let Some(untimed) = C::apply(decode, unit, packet, recovery, out) {
                let distinct_dts = packet.dts.is_some_and(|dts| Some(dts) != packet.pts);
                let time = packet
                    .dts
                    .or(packet.pts)
                    .filter(|_| distinct_dts || !untimed);
                decode.progress.timing.packet(packet.data.len(), time);
            }
            decode.settle(out);
            Ok(())
        })
    }

    fn finish(&mut self, out: &mut FrameQueue) -> Result<()> {
        self.step(|decode| {
            decode.reserve(0, out)?;
            C::before_finish(decode);
            decode.progress.timing.end();
            decode.settle(out);
            decode.pictures.flush(collect(&mut decode.leaving));
            C::finish_output(decode, out);
            Ok(())
        })
    }

    /// Runs `step`, which fails only before it changes anything but the
    /// caption bytes and the parameter sets; those are put back when it does.
    fn step(&mut self, step: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        let captions = self.captions.mark();
        let result = step(self);
        if result.is_err() {
            self.captions.rollback(captions);
            self.restore();
        } else {
            self.compact();
        }
        self.replaced.clear();
        result
    }

    /// Reserves all the memory the rest of a step can need, `bytes` being the
    /// caption bytes of its access unit: room for two more pictures (the
    /// fields of a frame), for every picture to leave and for the frames they
    /// make.
    fn reserve(&mut self, bytes: usize, out: &mut FrameQueue) -> Result<()> {
        let frames = self.pictures.len() + 2;
        let bytes = bytes
            + self
                .pictures
                .payloads()
                .map(|held| held.end - held.start)
                .sum::<usize>();
        self.pictures.try_reserve(2)?;
        self.leaving.try_reserve(frames)?;
        out.reserve(frames, bytes)
    }

    /// Puts back the parameter sets of a failed step, last replaced first.
    fn restore(&mut self) {
        while let Some(replaced) = self.replaced.pop() {
            self.codec.restore(replaced);
        }
        self.codec.forget_repeats();
    }

    fn read(&mut self, data: &[u8]) -> Result<(Unit<C::Picture>, Option<u32>)> {
        let mut unit = Unit {
            picture: None,
            start: self.codec.pending().unwrap_or(self.captions.bytes.len()),
            after_end: self.codec.after_end(),
            changed_sps: 0,
        };
        let mut recovery = None;
        for nal in nal_units(data, self.framing) {
            let Some(kind) = nal_type(C::CODEC, nal) else {
                continue;
            };
            let payload = payload(C::CODEC, nal);
            if is_sei(C::CODEC, kind) {
                if !(C::CODEC == Codec::Hevc && kind == hevc_kind::SUFFIX_SEI) {
                    recovery = recovery.or(self.read_sei(payload)?);
                }
            } else {
                self.parameter_set(kind, payload, &mut unit.changed_sps)?;
                self.codec.read(&mut unit, kind, nal)?;
            }
        }
        Ok((unit, recovery))
    }

    fn parameter_set(&mut self, kind: u8, payload: &[u8], changed: &mut u16) -> Result<()> {
        let [sps, pps] = C::SETS;
        if kind == sps || kind == pps {
            self.replaced.try_reserve(1)?;
            if let Some(set) = self.codec.replace(kind == sps, payload, changed)? {
                keep(&mut self.replaced, set);
            }
        }
        Ok(())
    }

    fn configure(&mut self, record: &[u8]) -> Result<()> {
        self.step(|decode| {
            for nal in configuration_units(C::CODEC, record) {
                if let Some(kind) = nal_type(C::CODEC, nal) {
                    let mut changed = 0;
                    decode.parameter_set(kind, payload(C::CODEC, nal), &mut changed)?;
                    decode.codec.changed(changed);
                }
            }
            Ok(())
        })
    }

    fn hold(
        &self,
        packet: VideoPacket<'_>,
        start: usize,
        timing: Option<Timing>,
        ticks: u32,
    ) -> Held<C::Fields> {
        Held {
            pts: packet.pts,
            duration: packet
                .duration
                .filter(|&d| d > 0)
                .or_else(|| timing.map(|timing| self.frame_period(timing, ticks))),
            start,
            end: self.captions.bytes.len(),
            fields: C::Fields::default(),
        }
    }

    /// Gathers an SEI NAL unit's caption bytes; returns a recovery point's
    /// `recovery_frame_cnt` (H.264).
    fn read_sei(&mut self, payload: &[u8]) -> Result<Option<u32>> {
        if self.sei.len() < payload.len() {
            self.sei.try_resize(payload.len(), 0)?;
        }
        let mut recovery = None;
        let mut result = Ok(());
        let captions = &mut self.captions;
        let h264 = C::CODEC == Codec::Avc;
        let wanted = |kind| kind == SEI_USER_DATA_REGISTERED || h264 && kind == SEI_RECOVERY_POINT;
        sei_messages(
            payload,
            self.sei.as_mut_slice(),
            wanted,
            |message| match message.payload_type {
                SEI_USER_DATA_REGISTERED if result.is_ok() => {
                    result = captions.sei(message.payload);
                }
                SEI_RECOVERY_POINT if h264 && recovery.is_none() => {
                    recovery = Rbsp::lenient(message.payload).ue().ok();
                }
                _ => {}
            },
        );
        result.map(|()| recovery)
    }

    /// The VUI frame period of `ticks` clock ticks in the time base: 0 when it
    /// is 1/1000 s or less.
    // A checked 64-bit division adds seven instructions on MPEG-2 caption workloads.
    fn frame_period(&self, timing: Timing, ticks: u32) -> i64 {
        let units = u128::from(timing.num_units_in_tick) * u128::from(ticks);
        let scale = u128::from(timing.time_scale);
        if units * 1000 <= scale {
            return 0;
        }
        let (num, den) = self.time_base;
        let ticks = units * u128::from(den) / (scale * u128::from(num.max(1)));
        i64::try_from(ticks).unwrap_or(i64::MAX)
    }

    /// Outputs the pictures that left.
    fn emit(&mut self, out: &mut FrameQueue) {
        for at in 0..self.leaving.len() {
            let (_, held) = self.leaving[at];
            self.output(held, out);
        }
        self.leaving.clear();
    }

    /// Outputs a frame, or keeps it (and those after it) in the output until
    /// the duration estimate it may need is settled and the start choice made.
    fn output(&mut self, held: Held<C::Fields>, out: &mut FrameQueue) {
        let bytes = &self.captions.bytes.as_bytes()[held.start..held.end];
        let progress = &mut self.progress;
        let shown = self.codec.shown();
        let needs_estimate = held.duration.is_none() && !settled(progress, shown);
        if progress.holding || needs_estimate || self.codec.choosing() {
            progress.holding = true;
            progress.needs_estimate |= held.duration.is_none();
            if !bytes.is_empty() {
                self.codec.record_kept(held.fields, out.kept());
            }
            out.push_kept(held.pts, held.duration, bytes);
            return;
        }
        let duration = held
            .duration
            .unwrap_or_else(|| estimate(progress, self.codec.shown(), self.time_base));
        out.push_reserved(held.pts, Some(duration), bytes);
    }

    /// Releases the frames kept once the duration estimate they need is
    /// settled and the start choice made.
    fn settle(&mut self, out: &mut FrameQueue) {
        let progress = &self.progress;
        if !progress.holding
            || self.codec.choosing()
            || progress.needs_estimate && !settled(progress, self.codec.shown())
        {
            return;
        }
        let estimate = self
            .progress
            .needs_estimate
            .then(|| estimate(&mut self.progress, self.codec.shown(), self.time_base));
        out.release(estimate, self.codec.take_skip());
        self.progress.holding = false;
        self.progress.needs_estimate = false;
    }

    /// Drops the bytes of pictures that have left once they outweigh the
    /// rest: the bytes still needed move to the front, in order.
    fn compact(&mut self) {
        let total = self.captions.bytes.len();
        if total < 4096 {
            return;
        }
        let pending = self.codec.pending().map_or(0, |start| total - start);
        let live: usize = pending
            + self
                .pictures
                .payloads()
                .map(|held| held.end - held.start)
                .sum::<usize>();
        if total < 2 * live {
            return;
        }
        let mut cursor = 0;
        let mut from = 0;
        loop {
            // The next range still needed, by start.
            let next = self
                .pictures
                .payloads()
                .filter(|held| held.start >= from && held.end > held.start)
                .map(|held| held.start)
                .min();
            let Some(start) = next else { break };
            let mut moved = None;
            for mut entry in self.pictures.entries_mut() {
                let held = entry.picture_mut();
                if held.start == start && held.end > held.start {
                    let len = held.end - held.start;
                    moved.get_or_insert((start, len));
                    held.start = cursor;
                    held.end = cursor + len;
                }
            }
            if let Some((start, len)) = moved {
                self.captions.bytes.copy_within(start..start + len, cursor);
                cursor += len;
                from = start + len;
            }
        }
        if let Some(start) = self.codec.pending() {
            self.captions.bytes.copy_within(start..total, cursor);
            self.codec.keep_pending(cursor);
            cursor += total - start;
        }
        for mut entry in self.pictures.entries_mut() {
            let held = entry.picture_mut();
            if held.end == held.start {
                held.start = 0;
                held.end = 0;
            }
        }
        self.captions.bytes.truncate(cursor);
    }
}

/// A sink that adds the pictures output to `list`, whose capacity the step
/// reserved.
fn collect<F: Copy>(list: &mut BudgetVec<(i32, Held<F>)>) -> impl FnMut(Leave<'_, Held<F>>) + '_ {
    |leave| {
        if let Leave::Output { poc, picture } = leave {
            debug_assert!(list.len() < list.capacity());
            // Within the reserved capacity, the push neither allocates nor
            // fails.
            let _ = list.try_push((poc, *picture));
        }
    }
}

/// Adds `item` to `list`, whose capacity the caller reserved.
fn keep<T>(list: &mut BudgetVec<T>, item: T) {
    debug_assert!(list.len() < list.capacity());
    // Within the reserved capacity, the push neither allocates nor fails.
    let _ = list.try_push(item);
}

/// The settled duration estimate, worked out once.
fn estimate(progress: &mut ClockProgress, shown: Option<&Shown>, time_base: (u32, u32)) -> i64 {
    let shown = shown.and_then(Shown::duration);
    *progress
        .estimate
        .get_or_insert_with(|| shown.unwrap_or_else(|| progress.timing.duration(time_base)))
}

fn settled(progress: &ClockProgress, shown: Option<&Shown>) -> bool {
    shown.map_or_else(
        || progress.timing.settled(),
        |shown| shown.duration().is_some(),
    )
}

impl Coding for Avc {
    const CODEC: Codec = Codec::Avc;
    const SETS: [u8; 2] = [avc_kind::SPS, avc_kind::PPS];
    type Set = AvcSet;
    type Picture = AvcPicture;
    type Fields = AvcHeld;

    fn new(pool: &Budget) -> Self {
        Self {
            tables: video::avc::Tables::new(pool),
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
        if matches!(kind, avc_kind::SLICE | avc_kind::IDR) {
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
    ) -> Option<bool> {
        let Some(AvcPicture { first, second }) = unit.picture else {
            decode.captions.bytes.truncate(unit.start);
            return Some(false);
        };
        let sps = decode.codec.tables.sps(first.sps_id)?;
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
        let untimed = decode.avc_picture(first, recovery, held, out);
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
            );
        }
        Some(untimed)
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

    fn finish_output(decode: &mut Decode<Self>, out: &mut FrameQueue) {
        decode.emit_avc(out);
        decode.codec.output.first_field = None;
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

impl Coding for Hevc {
    const CODEC: Codec = Codec::Hevc;
    const SETS: [u8; 2] = [hevc_kind::SPS, hevc_kind::PPS];
    type Set = HevcSet;
    type Picture = HevcPicture;
    type Fields = ();

    fn new(pool: &Budget) -> Self {
        Self {
            tables: video::hevc::Tables::new(pool),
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
        if matches!(kind, hevc_kind::EOS | hevc_kind::EOB) {
            if let Some(picture) = &mut unit.picture {
                picture.end_after = true;
            } else {
                unit.after_end = true;
            }
        } else if hevc_kind::is_slice(kind) && unit.picture.is_none() {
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
    ) -> Option<bool> {
        decode.codec.output.after_end = unit.after_end;
        decode.codec.changed(unit.changed_sps);
        let Some(HevcPicture { slice, end_after }) = unit.picture else {
            decode.codec.pending = Some(unit.start);
            return Some(false);
        };
        let fields = decode.codec.tables.sps(slice.sps_id)?.fields;
        let held = decode.hold(packet, unit.start, fields.timing, 1);
        decode.hevc_picture(slice, fields, unit.after_end, held, out);
        if end_after {
            decode.codec.output.after_end = true;
        }
        Some(false)
    }

    fn finish_output(decode: &mut Decode<Self>, out: &mut FrameQueue) {
        decode.emit(out);
        decode.codec.pending = None;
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
