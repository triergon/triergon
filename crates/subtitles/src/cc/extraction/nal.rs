//! Caption extraction from AVC and HEVC access units. Parameter sets and
//! slice headers drive `DecodedPictures`. Only registered user data in AVC
//! SEI and HEVC prefix SEI contributes caption bytes.
//!
//! Frames retain their packet PTS. Duration comes from a positive packet
//! duration, the SPS clock (two ticks for AVC frames and one for AVC fields
//! and HEVC pictures), or the initial packet rate estimate in `rate`.
//! Periods at or below 1 ms report zero. Length-prefixed AVC without
//! durations or VUI uses presentation order for its estimate.
//!
//! A step gathers data and parameter sets, then reserves room for the
//! pictures and the frames they can release before changing picture output.

mod avc;
mod hevc;

use super::queue::{FrameQueue, Publication};
use super::rate::{RateEstimate, Shown};
use super::{VideoPacket, captions::Gathered};
use crate::cc::video::nal::{
    Codec, Framing, SEI_RECOVERY_POINT, SEI_USER_DATA_REGISTERED, Timing, configuration_units,
    is_sei, nal_type, nal_units, payload, sei_messages,
};
use avc::Avc;
use hevc::Hevc;
use triergon_bitstream::{BitSource, Rbsp};
use triergon_core::{Budget, BudgetVec, Error, Result};
use triergon_framing::hevc as hevc_kind;
use triergon_framing::picture_output::{DecodedPictures, Leave};

/// A picture waiting in the buffer: its times and its caption bytes in the
/// gathered bytes.
#[derive(Clone, Copy, Debug)]
struct Held<Fields> {
    pts: Option<i64>,
    /// The packet's duration, or the VUI's frame period; `None` for the
    /// estimate from the decode times at output.
    duration: Option<i64>,
    start: usize,
    end: usize,
    fields: Fields,
}

#[derive(Debug)]
struct ClockProgress {
    timing: RateEstimate,
    estimate: Option<i64>,
    holding: bool,
    needs_estimate: bool,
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
    ) -> Result<Option<bool>>;
    fn before_finish(_decode: &mut Decode<Self>) {}
    fn finish_output(decode: &mut Decode<Self>, out: &mut FrameQueue) -> Result<()>;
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
    leaving_full: bool,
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
    // Keeps the enclosing extractor's field positions whatever the codec state
    // holds: 38,768 instructions fewer on a split H.264 MP4 and 65,525 fewer on
    // an HEVC MP4.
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
            leaving_full: false,
        }
    }

    fn push(&mut self, packet: VideoPacket<'_>, out: &mut FrameQueue) -> Result<()> {
        self.step(|decode| {
            let (unit, recovery) = decode.read(packet.data)?;
            let bytes = decode.captions.bytes.len() - unit.start;
            decode.reserve(bytes, out)?;
            if let Some(untimed) = C::apply(decode, unit, packet, recovery, out)? {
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
            decode
                .pictures
                .flush(collect(&mut decode.leaving, &mut decode.leaving_full));
            C::finish_output(decode, out)
        })
    }

    /// Runs `step`, which fails only before it changes anything but the
    /// caption bytes and the parameter sets; those are put back when it does.
    /// After `Error::Internal`, a broken reservation, pictures may be lost.
    fn step(&mut self, step: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        let captions = self.captions.mark();
        let result = step(self);
        let exhausted = std::mem::take(&mut self.leaving_full);
        let result = result.and({
            if exhausted {
                Err(Error::Internal("caption picture reservation exhausted"))
            } else {
                Ok(())
            }
        });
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
            if let Some(set) = self.codec.replace(kind == sps, payload, changed)?
                && let Err(refusal) = self.replaced.try_push(set)
            {
                self.codec.restore(refusal.value);
                return Err(refusal.error);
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
    fn emit(&mut self, out: &mut FrameQueue) -> Result<()> {
        for at in 0..self.leaving.len() {
            let (_, held) = self.leaving[at];
            self.output(held, out)?;
        }
        self.leaving.clear();
        Ok(())
    }

    /// Outputs a frame, or keeps it (and those after it) in the output until
    /// the duration estimate it may need is settled and the start choice made.
    fn output(&mut self, held: Held<C::Fields>, out: &mut FrameQueue) -> Result<()> {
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
            return out.push_reserved(held.pts, held.duration, bytes, Publication::Withheld);
        }
        let duration = held
            .duration
            .unwrap_or_else(|| estimate(progress, self.codec.shown(), self.time_base));
        out.push_reserved(held.pts, Some(duration), bytes, Publication::Ready)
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
fn collect<'a, F: Copy>(
    list: &'a mut BudgetVec<(i32, Held<F>)>,
    full: &'a mut bool,
) -> impl FnMut(Leave<'_, Held<F>>) + 'a {
    move |leave| {
        if let Leave::Output { poc, picture } = leave {
            *full |= list
                .extend_reserved(std::slice::from_ref(&(poc, *picture)))
                .is_err();
        }
    }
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
