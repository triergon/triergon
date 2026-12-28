//! Complete, bounded playback feed for one independent TS188 media segment.

use crate::feed::AdmittedCarriage;
use crate::feed::{FeedEvent, SegmentFeed, SegmentProfile};
use crate::transport::{Transport, TransportStep, check_extent, validate_reply};
use crate::{
    avc::{AvcRaster, AvcTsLimits},
    clock::{HlsAacClock, HlsAudioClockNs, ns_audio_clocks, resolve_aac_clocks},
    packet::UnitPacket,
    pmt::select_pid,
};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::container::CodecId;
use triergon_core::source::{Source, SourceOwner, SourceReply};
use triergon_core::{Budget, BudgetVec, Error, InputCursor, Result, WorkBudget};
use triergon_mpegts::psi::{ElementaryStream, ProgramMap, stream_type};
use triergon_mpegts::stream::{FaultKind, TraceEvent};
use triergon_mpegts::{
    AssemblyStep, PacketFormat, ParseLimits,
    compat::pes::{FeedPacket, PrivateAudioCarriage, PrivateAudioDescriptors, SpentLists},
};

mod lanes;
use lanes::{AudioAssembler, VideoAssembler};
pub use lanes::{HlsMediaAudioUnit, HlsMediaVideoUnit, HlsSegmentAudioUnit};

/// The AAC track an [`HlsSegmentReader`] reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HlsSegmentAudio {
    /// No audio.
    Disabled,
    /// The program's one AAC track, if it has one.
    #[default]
    Optional,
    /// The program's one AAC track; a segment without one fails with `Unsupported`.
    Required,
    /// The AAC track on this PID; a segment without it fails with `Unsupported`.
    Pid(u16),
}

/// Track selection, with explicit PIDs for ambiguous programs.
#[derive(Clone, Copy, Debug, Default)]
pub struct HlsSegmentTracks {
    /// The PID of the AVC track; `None` takes the program's one AVC track.
    pub video_pid: Option<u16>,
    /// The AAC track.
    pub audio: HlsSegmentAudio,
}

/// Bounds of one segment read.
#[derive(Clone, Copy, Debug)]
pub struct HlsSegmentLimits {
    /// The most source bytes (64 MiB by default); at least 188.
    pub maximum_source_bytes: usize,
    /// The most bytes of completed units (64 MiB by default); nonzero.
    pub maximum_feed_bytes: usize,
    /// The most access units of both tracks together (8,192 by default); nonzero.
    pub maximum_access_units: usize,
    /// The most source events, the carriers and tables the feed consumes
    /// without publishing included (10,000,000 by default).
    pub maximum_source_events: u64,
    /// Transport stream parse bounds.
    pub transport: ParseLimits,
    /// AVC access unit bounds.
    pub avc: AvcTsLimits,
}

impl Default for HlsSegmentLimits {
    fn default() -> Self {
        Self {
            maximum_source_bytes: 64 * 1024 * 1024,
            maximum_feed_bytes: 64 * 1024 * 1024,
            maximum_access_units: 8192,
            maximum_source_events: 10_000_000,
            transport: ParseLimits::default(),
            avc: AvcTsLimits::default(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Lane {
    Video,
    Audio,
}

/// The tracks a segment reads, as the active PMT of its program names them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProgramTracks {
    program: u16,
    video: u16,
    audio: Option<u16>,
    configuration_epoch: u64,
}

impl ProgramTracks {
    /// The lane of the track on `pid` of `program`, if it is one of these.
    fn lane(self, program: u16, pid: u16) -> Option<Lane> {
        if program != self.program {
            None
        } else if pid == self.video {
            Some(Lane::Video)
        } else if Some(pid) == self.audio {
            Some(Lane::Audio)
        } else {
            None
        }
    }
}

/// The resolved clock of a segment audio frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HlsSegmentAudioClock<'a> {
    /// Exact presentation and decode times with the AAC demux projection.
    Aac(&'a HlsAacClock),
    /// Integer nanoseconds for playlist mapping.
    Nanoseconds {
        /// Presentation time.
        pts: i64,
        /// Frame duration.
        duration: i64,
    },
}

impl<'a> HlsSegmentAudioClock<'a> {
    /// The exact AAC clock, if the segment was taken with that projection.
    pub fn aac(self) -> Option<&'a HlsAacClock> {
        match self {
            Self::Aac(clock) => Some(clock),
            Self::Nanoseconds { .. } => None,
        }
    }

    /// The presentation time and frame duration in nanoseconds, if resolved.
    pub fn nanoseconds(self) -> Option<(i64, i64)> {
        match self {
            Self::Aac(_) => None,
            Self::Nanoseconds { pts, duration } => Some((pts, duration)),
        }
    }
}

#[derive(Debug)]
enum Clocks {
    Aac(BudgetVec<HlsAacClock>),
    Nanoseconds(BudgetVec<HlsAudioClockNs>),
}

impl Clocks {
    fn get(&self, index: usize) -> Option<HlsSegmentAudioClock<'_>> {
        match self {
            Self::Aac(clocks) => clocks.as_slice().get(index).map(HlsSegmentAudioClock::Aac),
            Self::Nanoseconds(clocks) => {
                clocks
                    .as_slice()
                    .get(index)
                    .map(|clock| HlsSegmentAudioClock::Nanoseconds {
                        pts: clock.pts_ns,
                        duration: clock.duration_ns,
                    })
            }
        }
    }
}

/// One access unit of a segment.
#[derive(Debug)]
pub enum HlsFeedUnit<'a> {
    /// A video unit.
    Video(&'a HlsMediaVideoUnit),
    /// An audio frame with its segment clock.
    Audio(&'a HlsSegmentAudioUnit, HlsSegmentAudioClock<'a>),
}

/// The access units of one complete segment, in feed order, with their clocks.
#[derive(Debug)]
pub struct HlsSegment {
    video_pid: u16,
    audio_pid: Option<u16>,
    video: BudgetVec<HlsMediaVideoUnit>,
    audio: BudgetVec<HlsSegmentAudioUnit>,
    clocks: Clocks,
    order: BudgetVec<Lane>,
    initial_raster: AvcRaster,
    video_tail90: i64,
    feed_bytes: usize,
}

impl HlsSegment {
    /// The last AAC presentation tick with the demux projection, if resolved.
    pub fn audio_tail90(&self) -> Option<i64> {
        self.last_audio_clock()?
            .aac()
            .map(|clock| clock.demux90.pts_and_dts)
    }

    /// The last audio presentation time in nanoseconds, if resolved.
    pub fn audio_tail_ns(&self) -> Option<i64> {
        self.last_audio_clock()?.nanoseconds().map(|(pts, _)| pts)
    }

    fn last_audio_clock(&self) -> Option<HlsSegmentAudioClock<'_>> {
        self.clocks.get(self.audio.len().checked_sub(1)?)
    }

    /// Borrows one AVC or AAC access unit as a packet. The AAC view requires
    /// the exact AAC clock projection and an audio PID.
    pub fn packet<'a>(&self, unit: &HlsFeedUnit<'a>) -> Result<UnitPacket<'a>> {
        match *unit {
            HlsFeedUnit::Video(unit) => UnitPacket::video(
                self.video_pid,
                unit.avc()
                    .ok_or(Error::Unsupported("HLS packet view requires AVC"))?,
            ),
            HlsFeedUnit::Audio(
                HlsSegmentAudioUnit::Aac(frame),
                HlsSegmentAudioClock::Aac(clock),
            ) => UnitPacket::audio(
                self.audio_pid
                    .ok_or(Error::Invalid("HLS segment has no audio track"))?,
                frame,
                clock.pts,
                Some(clock.dts),
            ),
            HlsFeedUnit::Audio(..) => Err(Error::Unsupported(
                "HLS packet view requires an exact AAC clock",
            )),
        }
    }

    /// The raster of the first video unit.
    pub fn initial_raster(&self) -> AvcRaster {
        self.initial_raster
    }

    /// The latest video presentation time, in 90 kHz ticks.
    pub fn video_tail90(&self) -> i64 {
        self.video_tail90
    }

    /// The bytes of every unit together.
    pub fn feed_bytes(&self) -> usize {
        self.feed_bytes
    }

    /// The units in feed order.
    pub fn access_units(&self) -> impl ExactSizeIterator<Item = HlsFeedUnit<'_>> {
        FeedUnits {
            order: self.order.as_slice().iter(),
            video: self.video.as_slice().iter(),
            audio: self.audio.as_slice().iter().enumerate(),
            clocks: &self.clocks,
        }
    }
}

struct FeedUnits<'a> {
    order: std::slice::Iter<'a, Lane>,
    video: std::slice::Iter<'a, HlsMediaVideoUnit>,
    audio: std::iter::Enumerate<std::slice::Iter<'a, HlsSegmentAudioUnit>>,
    clocks: &'a Clocks,
}

impl<'a> Iterator for FeedUnits<'a> {
    type Item = HlsFeedUnit<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        Some(match self.order.next()? {
            Lane::Video => HlsFeedUnit::Video(self.video.next()?),
            Lane::Audio => {
                let (index, frame) = self.audio.next()?;
                HlsFeedUnit::Audio(frame, self.clocks.get(index)?)
            }
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.order.size_hint()
    }
}

impl ExactSizeIterator for FeedUnits<'_> {}

/// One step of a segment reader. `Ready(())` signals that the segment can be taken.
pub type HlsSegmentProgress = crate::UnitStep<(), std::convert::Infallible>;

#[derive(Clone, Copy, Debug)]
enum Turn {
    Read,
    Assemble(Lane),
}

#[expect(
    clippy::large_enum_variant,
    reason = "the live transport is polled in place"
)]
enum Phase<S: Source> {
    Live {
        transport: Transport<S, false>,
        turn: Turn,
    },
    Drain(Lane),
    Sealed {
        tracks: ProgramTracks,
        video_tail90: i64,
    },
    Taken,
    Failed,
}

enum Unit {
    Video(HlsMediaVideoUnit),
    Audio(HlsSegmentAudioUnit),
}

/// The AVC or HEVC coding standard of a media segment.
pub use triergon_framing::nal::Codec as HlsVideoCodec;

/// The audio codec of a media segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HlsAudioCodec {
    /// ADTS AAC.
    Aac,
    /// AC-3.
    Ac3,
    /// E-AC-3.
    Eac3,
}

impl From<HlsAudioCodec> for CodecId {
    fn from(codec: HlsAudioCodec) -> Self {
        match codec {
            HlsAudioCodec::Aac => Self::Aac,
            HlsAudioCodec::Ac3 => Self::Ac3,
            HlsAudioCodec::Eac3 => Self::Eac3,
        }
    }
}

/// The negotiated codecs for one independent segment. A supplied audio codec
/// requires one unambiguous matching track and at least one complete frame.
#[derive(Clone, Copy, Debug)]
pub struct HlsMediaProfile {
    /// The video codec; the program has one track of it.
    pub video: HlsVideoCodec,
    /// The audio codec, or `None` to read no audio.
    pub audio: Option<HlsAudioCodec>,
}

#[derive(Clone, Copy)]
enum TrackSelection {
    AvcAac(HlsSegmentTracks),
    Media(HlsMediaProfile),
}

impl TrackSelection {
    fn requires_audio(self) -> bool {
        match self {
            Self::AvcAac(tracks) => {
                matches!(
                    tracks.audio,
                    HlsSegmentAudio::Required | HlsSegmentAudio::Pid(_)
                )
            }
            Self::Media(profile) => profile.audio.is_some(),
        }
    }
}

struct Lanes {
    tracks: ProgramTracks,
    video: Option<VideoAssembler>,
    audio: Option<AudioAssembler>,
}

/// Reads an independent AVC or HEVC segment with selected audio through EOF.
/// Failure releases the source and staged units. Retry with a fresh reader.
pub struct HlsSegmentReader<S: Source> {
    pool: Budget,
    limits: HlsSegmentLimits,
    selection: TrackSelection,
    lanes: Option<Lanes>,
    phase: Phase<S>,
    pending: Option<Unit>,
    video: BudgetVec<HlsMediaVideoUnit>,
    audio: BudgetVec<HlsSegmentAudioUnit>,
    order: BudgetVec<Lane>,
    video_tail90: Option<i64>,
    feed_bytes: usize,
}

impl<S: Source> std::fmt::Debug for HlsSegmentReader<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let phase = match &self.phase {
            Phase::Live { .. } => "Live",
            Phase::Drain(_) => "Drain",
            Phase::Sealed { .. } => "Sealed",
            Phase::Taken => "Taken",
            Phase::Failed => "Failed",
        };
        f.debug_struct("HlsSegmentReader")
            .field("phase", &phase)
            .field("limits", &self.limits)
            .field("feed_bytes", &self.feed_bytes)
            .finish_non_exhaustive()
    }
}

impl<S: Source> HlsSegmentReader<S> {
    /// Opens the selected AVC and AAC tracks. Fails with `Invalid` for
    /// invalid limits or `Limit` for known lengths above `maximum_source_bytes`.
    pub fn new(
        input: InputCursor,
        source: S,
        tracks: HlsSegmentTracks,
        limits: HlsSegmentLimits,
    ) -> Result<Self> {
        Self::open(input, source, TrackSelection::AvcAac(tracks), limits)
    }

    /// Opens the selected codecs of one independent segment. Fails as [`Self::new`] does.
    pub fn new_media(
        input: InputCursor,
        source: S,
        profile: HlsMediaProfile,
        limits: HlsSegmentLimits,
    ) -> Result<Self> {
        Self::open(input, source, TrackSelection::Media(profile), limits)
    }

    /// Returns the completed segment with the exact AAC clock for PID
    /// selection, or nanoseconds for codec selection. Returns `None` before
    /// completion or after a successful take. A terminal failure returns `Closed`.
    pub fn take(&mut self, cancel: &AtomicBool) -> Result<Option<HlsSegment>> {
        if matches!(self.selection, TrackSelection::AvcAac(_)) {
            self.take_with(cancel, |reader| {
                resolve_aac_clocks(
                    &reader.pool,
                    reader.audio.as_slice(),
                    reader.limits.maximum_access_units,
                    cancel,
                    HlsSegmentAudioUnit::clock_facts,
                )
                .map(Clocks::Aac)
            })
        } else {
            self.take_with_ns_clocks(cancel)
        }
    }

    /// Returns the completed segment with nanosecond audio clocks regardless of
    /// how the tracks were selected. Completion and errors match [`Self::take`].
    pub fn take_with_ns_clocks(&mut self, cancel: &AtomicBool) -> Result<Option<HlsSegment>> {
        self.take_with(cancel, |reader| {
            ns_audio_clocks(&reader.audio, cancel, |frame| {
                let (pts, dts, duration) = frame.clock_facts();
                (pts.or(dts), duration)
            })
            .map(Clocks::Nanoseconds)
        })
    }

    fn open(
        input: InputCursor,
        source: S,
        selection: TrackSelection,
        limits: HlsSegmentLimits,
    ) -> Result<Self> {
        let source = SourceOwner::new(source);
        if limits.maximum_source_bytes < PacketFormat::Ts188.bytes()
            || limits.maximum_feed_bytes == 0
            || limits.maximum_access_units == 0
        {
            return Err(Error::Invalid("HLS segment limits"));
        }
        if let Some(length) = input.capabilities().length {
            check_extent(length, 0, limits.maximum_source_bytes)?;
        }
        let pool = input.budget().clone();
        let feed = SegmentFeed::new(
            input,
            limits.transport,
            match selection {
                TrackSelection::AvcAac(_) => SegmentProfile::AvcAac,
                TrackSelection::Media(_) => SegmentProfile::Media,
            },
        )?;
        Ok(Self {
            pool: pool.clone(),
            limits,
            selection,
            lanes: None,
            phase: Phase::Live {
                transport: Transport::new(feed, source, limits.maximum_source_events),
                turn: Turn::Read,
            },
            pending: None,
            video: BudgetVec::new(&pool),
            audio: BudgetVec::new(&pool),
            order: BudgetVec::new(&pool),
            video_tail90: None,
            feed_bytes: 0,
        })
    }

    /// Applies an outstanding reply. Returns false for a pending or empty data reply.
    /// Stale replies leave the active attempt intact.
    pub fn provide(&mut self, reply: &SourceReply) -> Result<bool> {
        validate_reply(reply, self.limits.maximum_source_bytes)?;
        let Phase::Live { transport, .. } = &mut self.phase else {
            return Err(Error::Closed);
        };
        let result = transport.provide(reply);
        if matches!(
            result,
            Err(Error::Transport | Error::Truncated | Error::Cancelled)
        ) {
            self.fail();
        }
        result
    }

    /// Reads and assembles within `work`. A terminal failure retires the reader.
    pub fn advance(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<HlsSegmentProgress> {
        if cancel.load(Ordering::Relaxed) {
            self.fail();
            return Err(Error::Cancelled);
        }
        match self.step(work, cancel) {
            Err(Error::Backpressure(pressure)) => Ok(HlsSegmentProgress::Backpressure(pressure)),
            Err(Error::Allocation) if !matches!(self.phase, Phase::Failed) => {
                Err(Error::Allocation)
            }
            Err(error) => {
                self.fail();
                Err(error)
            }
            other => other,
        }
    }

    fn take_with(
        &mut self,
        cancel: &AtomicBool,
        resolve: impl FnOnce(&Self) -> Result<Clocks>,
    ) -> Result<Option<HlsSegment>> {
        if cancel.load(Ordering::Relaxed) {
            self.fail();
            return Err(Error::Cancelled);
        }
        if matches!(self.phase, Phase::Failed) {
            return Err(Error::Closed);
        }
        let Phase::Sealed {
            tracks,
            video_tail90,
        } = self.phase
        else {
            return Ok(None);
        };
        let clocks = match resolve(self) {
            Ok(clocks) => clocks,
            Err(error) => {
                if !matches!(error, Error::Backpressure { .. } | Error::Allocation) {
                    self.fail();
                }
                return Err(error);
            }
        };
        let initial_raster = self.video.as_slice()[0].raster();
        self.phase = Phase::Taken;
        Ok(Some(HlsSegment {
            video_pid: tracks.video,
            audio_pid: tracks.audio,
            initial_raster,
            video_tail90,
            feed_bytes: self.feed_bytes,
            video: std::mem::replace(&mut self.video, BudgetVec::new(&self.pool)),
            audio: std::mem::replace(&mut self.audio, BudgetVec::new(&self.pool)),
            order: std::mem::replace(&mut self.order, BudgetVec::new(&self.pool)),
            clocks,
        }))
    }

    fn step(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<HlsSegmentProgress> {
        if let Some(unit) = self.pending.take() {
            if work.try_charge(1) {
                self.commit_unit(unit)?;
            } else {
                self.pending = Some(unit);
            }
            return Ok(HlsSegmentProgress::Yield);
        }
        match &mut self.phase {
            Phase::Live {
                transport,
                turn: Turn::Read,
            } => {
                let progress = match transport.poll(work, cancel, self.limits.maximum_source_bytes)
                {
                    Ok(progress) => progress,
                    Err(error) => {
                        if !matches!(error, Error::Backpressure(_)) {
                            self.fail();
                        }
                        return Err(error);
                    }
                };
                match progress {
                    TransportStep::Yield => {}
                    TransportStep::Event => {
                        let event = transport.take_event()?;
                        self.on_event(event)?;
                    }
                    TransportStep::NeedInput => {
                        return Ok(HlsSegmentProgress::NeedInput(transport.requested_input()?));
                    }
                    TransportStep::End => {
                        self.phase = Phase::Drain(Lane::Video);
                        const MISSING_VIDEO: Error =
                            Error::Invalid("HLS segment has no video configuration");
                        let lanes = self.lanes.as_mut().ok_or(MISSING_VIDEO)?;
                        lanes.video.as_mut().ok_or(MISSING_VIDEO)?.finish();
                        if let Some(audio) = &mut lanes.audio {
                            audio.finish();
                        }
                    }
                }
            }
            Phase::Live {
                turn: Turn::Assemble(Lane::Video),
                ..
            }
            | Phase::Drain(Lane::Video) => {
                const MISSING_LANE: Error = Error::Invalid("HLS video assembler unavailable");
                let lanes = self.lanes.as_mut().ok_or(MISSING_LANE)?;
                let video = lanes.video.as_mut().ok_or(MISSING_LANE)?;
                match video.poll(work, cancel)? {
                    AssemblyStep::Output(unit) => {
                        self.pending = Some(Unit::Video(unit));
                    }
                    AssemblyStep::Yield => {}
                    AssemblyStep::NeedPayload if matches!(self.phase, Phase::Live { .. }) => {
                        let lists = video.take_spent();
                        let pid = lanes.tracks.video;
                        self.reuse_pes_lists(Some(pid), lists);
                    }
                    AssemblyStep::Finished if matches!(self.phase, Phase::Drain(_)) => {
                        lanes.video = None;
                        self.phase = Phase::Drain(Lane::Audio);
                    }
                    _ => return Err(Error::Invalid("unexpected HLS video state")),
                }
            }
            Phase::Live {
                turn: Turn::Assemble(Lane::Audio),
                ..
            }
            | Phase::Drain(Lane::Audio) => {
                if let Some(lanes) = &mut self.lanes
                    && let Some(audio) = &mut lanes.audio
                {
                    match audio.poll(work, cancel)? {
                        AssemblyStep::Output(unit) => {
                            self.pending = Some(Unit::Audio(unit));
                        }
                        AssemblyStep::Yield => {}
                        AssemblyStep::NeedPayload if matches!(self.phase, Phase::Live { .. }) => {
                            let lists = audio.take_spent();
                            let pid = lanes.tracks.audio;
                            self.reuse_pes_lists(pid, lists);
                        }
                        AssemblyStep::Finished if matches!(self.phase, Phase::Drain(_)) => {
                            lanes.audio = None;
                            self.seal()?;
                        }
                        _ => return Err(Error::Invalid("unexpected HLS audio state")),
                    }
                } else {
                    self.seal()?;
                }
            }
            Phase::Sealed { .. } => return Ok(HlsSegmentProgress::Ready(())),
            Phase::Taken | Phase::Failed => return Err(Error::Closed),
        }
        if matches!(self.phase, Phase::Sealed { .. }) {
            Ok(HlsSegmentProgress::Ready(()))
        } else {
            Ok(HlsSegmentProgress::Yield)
        }
    }

    /// The observer of a track allocates nothing for its next PES when it gets
    /// back the lists of the one a reader has just consumed.
    fn reuse_pes_lists(&mut self, pid: Option<u16>, lists: SpentLists) {
        if let Phase::Live { transport, turn } = &mut self.phase {
            if let Some(pid) = pid {
                transport.engine.reuse_pes_lists(pid, lists);
            }
            *turn = Turn::Read;
        }
    }

    fn on_event(&mut self, event: FeedEvent) -> Result<()> {
        match event {
            FeedEvent::Event(event) => match event.source {
                TraceEvent::ProgramMap {
                    map,
                    active: true,
                    configuration_epoch,
                } => self.bind_program(&map, configuration_epoch)?,
                TraceEvent::Diagnostic(fault)
                    if fault.kind == FaultKind::Transport
                        || fault.pid.is_some_and(|pid| self.selected_pid(pid)) =>
                {
                    return Err(fault.error);
                }
                _ => {}
            },
            FeedEvent::Configuration(config) => self.configure(config)?,
            FeedEvent::Packet {
                packet: FeedPacket::Owned(packet),
                clock,
            } => self.on_pes(packet, clock)?,
            FeedEvent::Refusal { track, error, .. }
                if self
                    .lanes
                    .as_ref()
                    .is_some_and(|lanes| lanes.tracks.lane(track.program, track.pid).is_some()) =>
            {
                return Err(error);
            }
            _ => {}
        }
        Ok(())
    }

    #[inline(always)]
    fn on_pes(
        &mut self,
        packet: triergon_mpegts::compat::pes::DemuxPacket,
        clock: triergon_mpegts::compat::pes::DemuxTimeView,
    ) -> Result<()> {
        let lanes = self
            .lanes
            .as_mut()
            .ok_or(Error::Invalid("HLS packet precedes PMT"))?;
        let lane = lanes.tracks.lane(packet.program, packet.pid);
        let mut mailbox = Some(packet);
        let Phase::Live { turn, .. } = &mut self.phase else {
            return Err(Error::Internal("segment payload outside the live phase"));
        };
        match lane {
            Some(Lane::Video) => {
                let reader = lanes
                    .video
                    .as_mut()
                    .ok_or(Error::Invalid("HLS video packet precedes configuration"))?;
                if !reader.push(&mut mailbox, clock)? {
                    return Err(Error::Invalid("HLS video mailbox still busy"));
                }
                *turn = Turn::Assemble(Lane::Video);
            }
            Some(Lane::Audio) => {
                let reader = lanes
                    .audio
                    .as_mut()
                    .ok_or(Error::Invalid("HLS audio packet precedes configuration"))?;
                if !reader.push(&mut mailbox, clock)? {
                    return Err(Error::Invalid("HLS audio mailbox still busy"));
                }
                *turn = Turn::Assemble(Lane::Audio);
            }
            None => {}
        }
        Ok(())
    }

    /// Selects the tracks of the program's PMT, once per segment.
    // Inlining the PMT and carriage handlers raises gated HLS counts by 0.13–0.21%.
    #[cold]
    fn bind_program(&mut self, map: &ProgramMap, configuration_epoch: u64) -> Result<()> {
        if self.lanes.is_some() {
            return Err(Error::Unsupported("HLS segment changes active program map"));
        }
        self.lanes = Some(Lanes {
            tracks: select_tracks(
                map,
                self.selection,
                configuration_epoch,
                self.limits.transport,
            )?,
            video: None,
            audio: None,
        });
        Ok(())
    }

    /// Makes the assembler of a configured track, once per track.
    // Inlining the PMT and carriage handlers raises gated HLS counts by 0.13–0.21%.
    #[cold]
    fn configure(&mut self, config: AdmittedCarriage) -> Result<()> {
        let lanes = self
            .lanes
            .as_mut()
            .ok_or(Error::Invalid("HLS configuration precedes PMT"))?;
        if config.configuration_epoch != lanes.tracks.configuration_epoch {
            return Err(Error::Invalid("HLS configuration epoch"));
        }
        match lanes.tracks.lane(config.track.program, config.track.pid) {
            Some(Lane::Video) => {
                lanes.video = Some(VideoAssembler::bind(&self.pool, config, self.limits)?);
            }
            Some(Lane::Audio) => {
                lanes.audio = Some(AudioAssembler::bind(&self.pool, config)?);
            }
            None => {}
        }
        Ok(())
    }

    fn selected_pid(&self, pid: u16) -> bool {
        self.lanes
            .as_ref()
            .is_some_and(|lanes| lanes.tracks.video == pid || lanes.tracks.audio == Some(pid))
    }

    /// Stores a completed unit in feed order. On failure the unit stays pending.
    fn commit_unit(&mut self, unit: Unit) -> Result<()> {
        let (lane, total, video_pts) = match self.reserve_unit(&unit) {
            Ok(reserved) => reserved,
            Err(error) => {
                self.pending = Some(unit);
                return Err(error);
            }
        };
        match unit {
            Unit::Video(unit) => self.video.try_push(unit).map_err(|error| error.error)?,
            Unit::Audio(unit) => self.audio.try_push(unit).map_err(|error| error.error)?,
        }
        self.order.try_push(lane).map_err(|error| error.error)?;
        self.video_tail90 = self.video_tail90.max(video_pts);
        self.feed_bytes = total;
        Ok(())
    }

    /// Checks a unit against the feed limits and reserves its places: its lane, the
    /// feed bytes with it, and a video unit's presentation tick.
    fn reserve_unit(&mut self, unit: &Unit) -> Result<(Lane, usize, Option<i64>)> {
        let (lane, bytes, video_pts) = match unit {
            Unit::Video(unit) => (
                Lane::Video,
                unit.bytes(),
                Some(
                    unit.pts90()
                        .ok_or(Error::Unsupported("HLS video picture without PTS"))?,
                ),
            ),
            Unit::Audio(frame) => (Lane::Audio, frame.bytes().len(), None),
        };
        let total = self.feed_bytes.checked_add(bytes).ok_or(Error::Overflow)?;
        if total > self.limits.maximum_feed_bytes {
            return Err(Error::Limit {
                requested: total,
                maximum: self.limits.maximum_feed_bytes,
            });
        }
        reserve_one(&mut self.order, self.limits.maximum_access_units)?;
        match lane {
            Lane::Video => reserve_one(&mut self.video, self.limits.maximum_access_units)?,
            Lane::Audio => reserve_one(&mut self.audio, self.limits.maximum_access_units)?,
        }
        Ok((lane, total, video_pts))
    }

    fn seal(&mut self) -> Result<()> {
        if self.video.is_empty() {
            return Err(Error::Invalid("HLS segment produced no video pictures"));
        }
        if self.selection.requires_audio() && self.audio.is_empty() {
            return Err(Error::Invalid(
                "HLS segment produced no required audio frames",
            ));
        }
        let video_tail90 = self
            .video_tail90
            .ok_or(Error::Invalid("sealed video clock"))?;
        let tracks = self
            .lanes
            .take()
            .ok_or(Error::Invalid("sealed segment tracks"))?
            .tracks;
        self.phase = Phase::Sealed {
            tracks,
            video_tail90,
        };
        Ok(())
    }

    fn fail(&mut self) {
        self.phase = Phase::Failed;
        self.lanes = None;
        self.pending = None;
        self.video = BudgetVec::new(&self.pool);
        self.audio = BudgetVec::new(&self.pool);
        self.order = BudgetVec::new(&self.pool);
    }
}

fn select_tracks(
    map: &ProgramMap,
    selection: TrackSelection,
    configuration_epoch: u64,
    limits: ParseLimits,
) -> Result<ProgramTracks> {
    const AMBIGUOUS: &str = "HLS segment requires explicit PID selection";
    let (video_type, video_pid, video_missing, audio) = match selection {
        TrackSelection::AvcAac(tracks) => {
            let audio = match tracks.audio {
                HlsSegmentAudio::Disabled => None,
                HlsSegmentAudio::Optional => Some((HlsAudioCodec::Aac, None, None)),
                HlsSegmentAudio::Required => Some((
                    HlsAudioCodec::Aac,
                    None,
                    Some("HLS segment has no required AAC track"),
                )),
                HlsSegmentAudio::Pid(pid) => Some((
                    HlsAudioCodec::Aac,
                    Some(pid),
                    Some("HLS segment has no requested AAC PID"),
                )),
            };
            (
                stream_type::H264,
                tracks.video_pid,
                "HLS segment has no selected AVC track",
                audio,
            )
        }
        TrackSelection::Media(profile) => {
            let video_type = match profile.video {
                HlsVideoCodec::Avc => stream_type::H264,
                HlsVideoCodec::Hevc => stream_type::HEVC,
            };
            let audio = profile
                .audio
                .map(|codec| (codec, None, Some("HLS segment has no matching audio track")));
            (
                video_type,
                None,
                "HLS segment has no matching video track",
                audio,
            )
        }
    };
    let video = select_pid(
        map,
        video_pid,
        |stream| Ok(stream.stream_type == video_type),
        AMBIGUOUS,
    )?
    .ok_or(Error::Unsupported(video_missing))?;
    let audio = if let Some((codec, pid, missing)) = audio {
        let selected = select_pid(
            map,
            pid,
            |stream| media_audio_matches(map, stream, codec, limits),
            AMBIGUOUS,
        )?;
        if let (None, Some(reason)) = (selected, missing) {
            return Err(Error::Unsupported(reason));
        }
        selected
    } else {
        None
    };
    Ok(ProgramTracks {
        program: map.header.extension,
        video,
        audio,
        configuration_epoch,
    })
}

fn media_audio_matches(
    map: &ProgramMap,
    stream: &ElementaryStream,
    codec: HlsAudioCodec,
    limits: ParseLimits,
) -> Result<bool> {
    use PrivateAudioCarriage as Dolby;
    if codec == HlsAudioCodec::Aac {
        return Ok(stream.stream_type == stream_type::AAC_ADTS);
    }
    match stream.stream_type {
        stream_type::ATSC_AC3 if codec == HlsAudioCodec::Ac3 => {}
        stream_type::ATSC_EAC3 if codec == HlsAudioCodec::Eac3 => {}
        stream_type::PES_PRIVATE_DATA if Dolby::is_signalled_by_dvb_descriptor(stream) => {}
        _ => return Ok(false),
    }
    let carriage = Dolby::from_hls_pmt(
        stream.stream_type,
        PrivateAudioDescriptors {
            program: map.program_descriptors.as_ref(),
            elementary: stream.descriptor_bytes.as_ref(),
        },
        limits,
    )?;
    Ok(matches!(
        (codec, carriage),
        (
            HlsAudioCodec::Ac3,
            Dolby::DvbAc3Tag | Dolby::PrivateType81Ac3
        ) | (
            HlsAudioCodec::Eac3,
            Dolby::DvbEac3Tag | Dolby::PrivateType87Eac3
        )
    ))
}

fn reserve_one<T>(list: &mut BudgetVec<T>, maximum: usize) -> Result<()> {
    let needed = list.len().checked_add(1).ok_or(Error::Overflow)?;
    if needed > maximum {
        return Err(access_unit_count_limit());
    }
    if needed > list.capacity() {
        let target = list.capacity().saturating_mul(2).max(4).min(maximum);
        match list.try_reserve_exact(target - list.len()) {
            Err(Error::Backpressure { .. } | Error::Allocation) if target > needed => {
                list.try_reserve_exact(1)?;
            }
            other => other?,
        }
    }
    Ok(())
}

// Constructing the count error inline raises gated AVC/AAC segment counts by 0.134%.
#[cold]
#[inline(never)]
fn access_unit_count_limit() -> Error {
    Error::Policy("HLS access unit count")
}

#[cfg(test)]
mod tests {
    use super::*;
    use triergon_core::source::ByteSource;
    use triergon_core::{Bytes, SourceCapabilities, SourceId};

    const BASELINE: &[u8] = include_bytes!("../../playback/tests/fixtures/hls/baseline-stereo.ts");

    fn baseline() -> (Budget, InputCursor, ByteSource) {
        let pool = Budget::new(1024 * 1024).unwrap();
        let source = SourceId(1);
        let cursor = InputCursor::new(
            &pool,
            source,
            SourceCapabilities {
                length: Some(BASELINE.len() as u64),
                random_access: false,
            },
            4096,
        )
        .unwrap();
        let bytes = Bytes::copy_from_slice(&pool, BASELINE).unwrap();
        (pool, cursor, ByteSource::new(source, bytes, 4096).unwrap())
    }

    #[test]
    fn borrowed_media_spans_match_contiguous_feed_after_reader_drop() {
        let (pool, cursor, source) = baseline();
        let mut reader = HlsSegmentReader::new_media(
            cursor,
            source,
            HlsMediaProfile {
                video: HlsVideoCodec::Avc,
                audio: Some(HlsAudioCodec::Aac),
            },
            HlsSegmentLimits::default(),
        )
        .unwrap();
        let cancel = AtomicBool::new(false);
        for _ in 0..10_000 {
            if matches!(
                reader.advance(&mut WorkBudget::new(4096), &cancel).unwrap(),
                HlsSegmentProgress::Ready(())
            ) {
                break;
            }
        }
        let segment = reader.take(&cancel).unwrap().unwrap();
        drop(reader);
        let foreign_pool = Budget::new(4096).unwrap();
        let mut video_units = 0;
        for unit in segment.access_units() {
            if let HlsFeedUnit::Video(unit) = unit {
                let borrowed = unit.feed_spans().flatten().copied().collect::<Vec<_>>();
                assert_eq!(borrowed, unit.contiguous_feed(&pool).unwrap().as_ref());
                assert!(matches!(
                    unit.contiguous_feed(&foreign_pool),
                    Err(Error::ForeignPool)
                ));
                video_units += 1;
            }
        }
        assert!(video_units > 0);
        drop(segment);
        assert_eq!(pool.used(), Budget::control_storage_bytes());
    }

    #[test]
    fn suppressed_source_events_charge_the_segment_event_limit() {
        let (_pool, cursor, source) = baseline();
        let feed =
            SegmentFeed::new(cursor, ParseLimits::default(), SegmentProfile::AvcAac).unwrap();
        let mut transport = Transport::new(feed, SourceOwner::new(source), 1);
        assert!(matches!(
            transport.poll(
                &mut WorkBudget::new(4096),
                &AtomicBool::new(false),
                BASELINE.len()
            ),
            Err(Error::Policy("HLS segment source event count"))
        ));
        assert!(transport.pending.is_none());
    }
}
