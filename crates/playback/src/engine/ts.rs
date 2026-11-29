//! The transport stream engine: source events with their clocks, and the demux
//! PES of selected or discovered tracks.

pub(crate) mod feed;
pub(crate) mod tracks;

use crate::compat::pes::{AdmittedCarriage, Carriage, MAXIMUM_SELECTIONS, PidSelection};
use crate::engine::TrackFact;
use crate::engine::ts::feed::{FeedStep, TsStepProjection};
use crate::engine::ts::tracks::{PesTrack, PesTracks, TrackUpdate};
use crate::event::TsEvent;
use crate::{MAXIMUM_TRACKS, Result, SeekIntent, TrackKey};
use std::{num::NonZeroU16, sync::atomic::AtomicBool};
use triergon_core::source::SourceReply;
use triergon_core::{BudgetVec, Error, InputCursor, Step, WorkBudget};
use triergon_mpegts::stream::{FeedContinuation, FeedItem, TraceEvent, TransportStream};
use triergon_mpegts::{
    self as ts,
    clock::{ClockKey, SourceTimePolicy, source_timestamp},
};
use ts::compat::pes::{
    DemuxClock, FeedPacket, ReadyContinuation, SourceContext, selected_track_kind,
};
use ts::psi::DescriptorNamespace;
use ts::transport::pid;
#[derive(Debug)]
#[repr(C)]
struct Program {
    tsid: Option<u16>,
    pcr_pid: Option<u16>,
    id: NonZeroU16,
}

// Two four-byte optional fields and the two-byte program number fill the same size on both widths.
const _: () = assert!(size_of::<Option<Program>>() == 10);

impl Program {
    fn new(id: u16) -> Result<Self> {
        let id = NonZeroU16::new(id).ok_or(Error::Invalid(
            "demux clock requires a nonzero program number",
        ))?;
        Ok(Self {
            tsid: None,
            pcr_pid: None,
            id,
        })
    }
}

// One extra slot denotes the end of a bounded track scan.
const _: () = {
    assert!(MAXIMUM_TRACKS < u8::MAX as usize);
    assert!(MAXIMUM_SELECTIONS < u8::MAX as usize);
};

#[derive(Clone, Copy, Debug)]
#[repr(transparent)]
struct TrackSlot(std::num::NonZeroU8);

impl TrackSlot {
    fn at(index: usize) -> Self {
        debug_assert!(index <= MAXIMUM_TRACKS.max(MAXIMUM_SELECTIONS));
        Self(std::num::NonZeroU8::MIN.saturating_add(index as u8))
    }

    fn index(self) -> usize {
        usize::from(self.0.get()) - 1
    }
}

/// TS delivery mode and track discovery policy.
// Preserve the byte encoding used on the per-carrier path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Delivery {
    /// Source events, plus demux PES of the tracks found in the segment's own PMT.
    Segment = 0,
    /// Demux PES only, to a progressive reader: compact payloads of the registered
    /// carriages, owned payloads of the others.
    Progressive = 2,
    /// Demux PES only, to an AVC and AAC segment reader.
    AvcAacFeed = 3,
    /// Demux PES only, to a media segment reader (HLS audio carriage rules).
    MediaFeed = 4,
    /// Source events of a declared program, plus demux PES of the selected PIDs.
    Program = 5,
}

impl Delivery {
    /// Whether the tracks come from the stream's own PMT.
    #[inline]
    pub(crate) const fn discovers_tracks(self) -> bool {
        !matches!(self, Self::Program)
    }

    /// Whether only the PES feed is delivered, not the source events.
    #[inline]
    pub(crate) const fn is_feed(self) -> bool {
        matches!(self, Self::Progressive | Self::AvcAacFeed | Self::MediaFeed)
    }
}

/// Whether a TS engine's observers are bound to a startup context of its input.
#[derive(Debug)]
pub(crate) enum Binding {
    /// They take carrier positions from the events alone.
    Unbound,
    /// Bound to the startup context of an input.
    Bound(ts::compat::input::InputContext),
    /// Bound to an M2TS prefix input that lost its carrier grid: every selected
    /// track is refused, and no observer is bound again.
    GridLost,
}

impl Binding {
    /// Whether the engine was bound to a startup context, also after its grid was lost.
    #[inline]
    const fn is_bound(&self) -> bool {
        !matches!(self, Self::Unbound)
    }
}

/// How a TS engine's source entities end.
#[derive(Debug)]
pub(crate) enum Entities {
    /// One entity, whose end ends the stream.
    One,
    /// A sequence of entities, each of whose ends is reported.
    Sequence,
    /// A sequence whose current entity reported this end, until the caller
    /// continues with the next entity or finishes the logical source.
    AtEnd(ts::stream::MediaEntityEnd),
}

#[derive(Clone, Copy, Debug)]
#[repr(u8)]
pub(super) enum Completion {
    Pending,
    Ended,
}

// The 0/1 tag also supplies the active-observer option tag while draining.
#[derive(Clone, Copy, Debug)]
#[repr(u8)]
pub(super) enum Life {
    Reading,
    Draining(Completion),
}

impl Life {
    #[inline]
    const fn drains(self) -> bool {
        matches!(self, Self::Draining(_))
    }

    #[inline]
    const fn ended(self) -> bool {
        matches!(self, Self::Draining(Completion::Ended))
    }

    fn finish(&mut self) {
        *self = Self::Draining(Completion::Ended);
    }
}

/// The transport stream demuxer of one program: the engine of
/// [`Engine::Ts`](crate::Engine::Ts) and of the PES feed.
#[derive(Debug)]
// Fields in the order the compiler chose for them, held by `repr(C)`.
#[cfg_attr(target_pointer_width = "64", repr(C))]
pub struct TsEngine {
    pub(super) source_pes_clock: Option<DemuxClock>,
    pub(super) pes_clock: Option<DemuxClock>,
    pub(super) policy: SourceTimePolicy,
    pub(super) stream: TransportStream,
    pes_active: Option<TrackSlot>,
    pes_updates_from: Option<TrackSlot>,
    pub(super) pes_pending: Option<FeedPacket>,
    pub(super) pending: Option<TraceEvent>,
    pub(super) entities: Entities,
    pub(super) limits: ts::ParseLimits,
    pub(crate) input: InputCursor,
    pub(crate) binding: Binding,
    pub(super) pes_tracks: PesTracks,
    pub(super) facts: BudgetVec<TrackFact>,
    pes_adopting: u8,
    pub(super) event_ordinal: u64,
    pub(super) suppressed_events: u64,
    program: Option<Program>,
    pub(super) format: ts::PacketFormat,
    pub(super) life: Life,
    pub(super) namespace: DescriptorNamespace,
    pub(super) delivery: Delivery,
}

#[cfg(target_arch = "aarch64")]
const _: () = assert!(size_of::<TsEngine>() <= 5_440);
#[cfg(all(target_arch = "arm", target_os = "linux"))]
const _: () = assert!(size_of::<TsEngine>() <= 4_104);

impl TsEngine {
    fn program_id(&self) -> Result<u16> {
        self.program
            .as_ref()
            .map(|program| program.id.get())
            .ok_or(Error::Internal("TS program is undiscovered"))
    }

    pub(super) fn start_draining(&mut self) {
        self.life = Life::Draining(Completion::Pending);
    }

    /// Starts replaying the stream from its start with fresh tables, clocks and observers.
    pub(crate) fn begin_seek(&mut self, intent: &SeekIntent) -> Result<()> {
        if self.delivery.discovers_tracks() {
            return Err(Error::Unsupported("seek needs a fresh TS segment"));
        }
        if self.binding.is_bound() {
            return Err(Error::Unsupported(
                "PES playback needs a fresh startup context after seek",
            ));
        }
        if !self.input.capabilities().random_access {
            return Err(Error::Unsupported("TS replay needs source rewind"));
        }
        let TrackKey::Ts { program, pid: _ } = intent.track else {
            return Err(Error::Invalid("seek track format"));
        };
        if !self
            .program
            .as_ref()
            .is_some_and(|current| current.id.get() == program)
        {
            return Err(Error::Invalid("seek source program"));
        }
        if matches!(self.policy, SourceTimePolicy::Unanchored)
            && intent.clock == crate::ClockChoice::Source
        {
            return Err(Error::Unsupported("unanchored TS source time"));
        }
        self.input.reset(0)?;
        self.stream = TransportStream::new_with_namespace(
            self.input.budget().clone(),
            self.format,
            self.limits,
            program,
            self.namespace,
        )?;
        self.source_pes_clock = Some(DemuxClock::new(program)?);
        self.program = Some(Program::new(program)?);
        self.pending = None;
        self.life = Life::Reading;
        for track in self.pes_tracks.as_mut_slice() {
            track.observer = None;
            track.update = None;
        }
        self.pes_active = None;
        self.pes_adopting = 0;
        self.pes_pending = None;
        self.pes_clock = Some(DemuxClock::new(program)?);
        self.event_ordinal = 0;
        self.pes_updates_from = None;
        if matches!(self.entities, Entities::AtEnd(_)) {
            self.entities = Entities::Sequence;
        }
        Ok(())
    }
    fn from_stream(
        input: InputCursor,
        format: ts::PacketFormat,
        limits: ts::ParseLimits,
        policy: SourceTimePolicy,
        namespace: DescriptorNamespace,
        stream: TransportStream,
    ) -> Result<Self> {
        let pool = input.budget().clone();
        let selected_program = stream.selected_program();
        let clock = || selected_program.map(DemuxClock::new).transpose();
        let program = selected_program.map(Program::new).transpose()?;
        Ok(Self {
            binding: Binding::Unbound,
            stream,
            source_pes_clock: clock()?,
            input,
            format,
            program,
            limits,
            policy,
            namespace,
            facts: BudgetVec::new(&pool),
            pending: None,
            life: Life::Reading,
            pes_tracks: PesTracks::Inline(None),
            pes_active: None,
            pes_adopting: 0,
            pes_pending: None,
            pes_clock: clock()?,
            event_ordinal: 0,
            suppressed_events: 0,
            pes_updates_from: None,
            delivery: Delivery::Program,
            entities: Entities::One,
        })
    }

    /// The source events of `program`; see [`Engine::ts`].
    pub(crate) fn program(
        input: InputCursor,
        format: ts::PacketFormat,
        program: u16,
        limits: ts::ParseLimits,
        policy: SourceTimePolicy,
        namespace: DescriptorNamespace,
    ) -> Result<Self> {
        let stream = TransportStream::new_with_namespace(
            input.budget().clone(),
            format,
            limits,
            program,
            namespace,
        )?;
        Self::from_stream(input, format, limits, policy, namespace, stream)
    }

    /// The source events of `program` and the demux PES of the selected
    /// PIDs: 1 to [`MAXIMUM_SELECTIONS`] distinct PIDs from 1 below the null PID.
    pub(crate) fn with_selections(
        input: InputCursor,
        format: ts::PacketFormat,
        program: u16,
        limits: ts::ParseLimits,
        policy: SourceTimePolicy,
        namespace: DescriptorNamespace,
        selections: &[PidSelection],
    ) -> Result<Self> {
        if selections.is_empty() {
            return Err(Error::Invalid("PES program selection has no PIDs"));
        }
        if selections.len() > MAXIMUM_SELECTIONS {
            return Err(Error::Limit {
                requested: selections.len(),
                maximum: MAXIMUM_SELECTIONS,
            });
        }
        if selections
            .iter()
            .any(|selection| !(1..pid::NULL).contains(&selection.pid))
        {
            return Err(Error::Invalid(
                "selected PES PID must be between 1 and 8190",
            ));
        }
        let engine = Self::program(input, format, program, limits, policy, namespace)?;
        let pes_tracks = if let [selection] = selections {
            PesTracks::Inline(Some(PesTrack::new(*selection)))
        } else {
            let mut tracks = BudgetVec::new(engine.input.budget());
            tracks.try_reserve_exact(selections.len())?;
            for selection in selections {
                tracks
                    .try_push(PesTrack::new(*selection))
                    .map_err(|e| e.error)?;
            }
            tracks.as_mut_slice().sort_unstable_by_key(PesTrack::pid);
            if tracks
                .as_slice()
                .windows(2)
                .any(|pair| pair[0].pid() == pair[1].pid())
            {
                return Err(Error::Invalid("duplicate PID in PES program selection"));
            }
            PesTracks::Multiple(tracks)
        };
        Ok(Self {
            pes_tracks,
            ..engine
        })
    }

    /// The source events of `program` and the demux PES of one PID, with the
    /// observer bound to the startup context of this input.
    pub(crate) fn with_bound_input(
        input: InputCursor,
        format: ts::PacketFormat,
        program: u16,
        limits: ts::ParseLimits,
        policy: SourceTimePolicy,
        selection: PidSelection,
        context: ts::compat::input::InputContext,
    ) -> Result<Self> {
        context.validate_cursor(&input)?;
        let engine = Self::program(
            input,
            format,
            program,
            limits,
            policy,
            DescriptorNamespace::Unspecified,
        )?;
        Ok(Self {
            pes_tracks: PesTracks::Inline(Some(PesTrack::new(selection))),
            binding: Binding::Bound(context),
            ..engine
        })
    }

    /// The engine of a [`ProgressiveFeed`](crate::pes_feed::ProgressiveFeed), built
    /// straight into it: [`Self::segment`] and a move into the feed doubled the
    /// engine-sized temporaries of its caller (+0.66% of the instructions of a short
    /// compact feed). Out of line, as `segment` is: inlined into the progressive
    /// worker's operation it cost the reordered progressive input +0.074%.
    #[inline(never)]
    pub(crate) fn progressive(
        input: InputCursor,
        limits: ts::ParseLimits,
    ) -> Result<crate::pes_feed::ProgressiveFeed> {
        let namespace = DescriptorNamespace::Unspecified;
        let stream = TransportStream::new_single_program_progressive_feed(
            input.budget().clone(),
            limits,
            namespace,
        )?;
        let engine = Self::from_stream(
            input,
            ts::PacketFormat::Ts188,
            limits,
            SourceTimePolicy::Unanchored,
            namespace,
            stream,
        )?;
        Ok(crate::pes_feed::Feed(Self {
            delivery: Delivery::Progressive,
            ..engine
        }))
    }

    /// `delivery` is one of the modes that discover their tracks.
    // Out of line, as it is with three callers: inlined into the segment feed's
    // opener it cost HLS segments up to +0.157% of their instructions.
    #[inline(never)]
    pub(crate) fn segment(
        input: InputCursor,
        limits: ts::ParseLimits,
        policy: SourceTimePolicy,
        namespace: DescriptorNamespace,
        discovery: Delivery,
    ) -> Result<Self> {
        let budget = input.budget().clone();
        let stream = if discovery.is_feed() {
            TransportStream::new_single_program_feed(budget, limits, namespace)?
        } else {
            TransportStream::new_single_program_segment(budget, limits, namespace)?
        };
        let engine = Self::from_stream(
            input,
            ts::PacketFormat::Ts188,
            limits,
            policy,
            namespace,
            stream,
        )?;
        Ok(Self {
            delivery: discovery,
            ..engine
        })
    }

    /// Hands a source reply to the input; true when it was accepted.
    pub(crate) fn provide(&mut self, reply: &SourceReply) -> Result<bool> {
        reply.provide_to(&mut self.input)
    }

    /// Source events the feed consumed without delivering since the last call.
    pub(crate) fn take_suppressed_events(&mut self) -> u64 {
        std::mem::take(&mut self.suppressed_events)
    }

    /// Hands a consumed PES's lists back to the observer of `pid` for its next PES.
    pub(crate) fn reuse_pes_lists(&mut self, pid: u16, lists: ts::compat::pes::SpentLists) {
        let Some(index) = self.pes_tracks.index(pid) else {
            return;
        };
        if let Some(observer) = self.pes_tracks.as_mut_slice()[index].observer.as_mut() {
            if let Some(spans) = lists.spans {
                observer.reuse_payload_spans(spans);
            }
            if let Some(header) = lists.header {
                observer.reuse_header_ranges(header);
            }
        }
    }

    fn offer_transport(
        &mut self,
        index: usize,
        mut packet: ts::transport::TransportPacket,
        context: SourceContext,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        let track = &mut self.pes_tracks.as_mut_slice()[index];
        if let Some(observer) = track.observer.as_mut() {
            match observer.append_ready_continuation(&mut packet, context, work, cancel)? {
                ReadyContinuation::Buffered => return Ok(true),
                ReadyContinuation::Complete => {
                    self.pes_active = Some(TrackSlot::at(index));
                    return Ok(false);
                }
                ReadyContinuation::Unhandled => {}
            }
            let pushed = if self.binding.is_bound() {
                observer.push_with_input(packet, context, &self.input)
            } else {
                observer.push(packet, context)
            };
            match pushed {
                Ok(()) => self.pes_active = Some(TrackSlot::at(index)),
                Err(rejected) => {
                    track.refuse(rejected.error);
                    self.pes_updates_from = Some(TrackSlot::at(index));
                }
            }
            return Ok(false);
        }
        Ok(true)
    }

    fn source_context(&self) -> SourceContext {
        SourceContext {
            source_event_ordinal: self.event_ordinal,
            epochs: self.stream.source_epochs(),
            byte_run_epoch: None,
        }
    }

    const FEED_EVENT_QUANTUM: u64 = 64;

    fn poll_feed_stream(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<TraceEvent>> {
        let tracks = &mut self.pes_tracks;
        let active = &mut self.pes_active;
        let ordinal = self.event_ordinal;
        let suppressed = self.suppressed_events;
        self.stream.poll_feed_with_payload_runs(
            &mut self.input,
            work,
            cancel,
            &mut |item, omitted, epochs, work| {
                let packet = match item {
                    FeedItem::Carrier(packet) => packet,
                    FeedItem::PayloadRun(run) => {
                        // Leave the carrier that triggers a yield to the
                        // ordinary path, including its deferred continuity event.
                        let maximum = (Self::FEED_EVENT_QUANTUM - 1)
                            .saturating_sub(suppressed.saturating_add(omitted))
                            .div_ceil(2) as usize;
                        if maximum >= 2
                            && active.is_none()
                            && let Some(source_event_ordinal) = ordinal.checked_add(omitted)
                            && let Some(index) = tracks.index(run.pid())
                            && let Some(observer) = tracks.as_mut_slice()[index].observer.as_mut()
                            && run.append_ready(
                                observer,
                                SourceContext {
                                    source_event_ordinal,
                                    epochs,
                                    byte_run_epoch: None,
                                },
                                maximum,
                                work,
                            )?
                        {
                            return Ok(FeedContinuation::Buffered);
                        }
                        return Ok(FeedContinuation::Emit);
                    }
                };
                // Leave one unit for event consumption in addition to the append.
                if work.remaining() < 3 {
                    return Ok(FeedContinuation::Emit);
                }
                if let Some(index) = tracks.index(packet.pid())
                    && let Some(observer) = tracks.as_mut_slice()[index].observer.as_mut()
                {
                    let context = SourceContext {
                        source_event_ordinal: ordinal
                            .checked_add(omitted)
                            .ok_or(Error::Overflow)?,
                        epochs,
                        byte_run_epoch: None,
                    };
                    match packet.append_ready_continuation(observer, context, work, cancel)? {
                        ReadyContinuation::Unhandled => return Ok(FeedContinuation::Emit),
                        ReadyContinuation::Buffered => {}
                        ReadyContinuation::Complete => *active = Some(TrackSlot::at(index)),
                    }
                }
                let charged = work.try_charge(1);
                debug_assert!(charged);
                if active.is_some()
                    || work.remaining() == 0
                    || suppressed.saturating_add(omitted) >= Self::FEED_EVENT_QUANTUM - 1
                {
                    Ok(FeedContinuation::Yield)
                } else {
                    Ok(FeedContinuation::Buffered)
                }
            },
        )
    }

    fn project_pending_packet<T: TsStepProjection>(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        storage: &mut T::Storage,
    ) -> Result<T> {
        let mut clock = Err(Error::Invalid("pending PES packet missing"));
        let packet = self.pes_pending.take_if(|packet| {
            clock = (|| {
                // The PMT installs the projector before a PES can be delivered.
                let projector = self
                    .pes_clock
                    .as_mut()
                    .ok_or(Error::Invalid("PES packet before program discovery"))?;
                let (pid, epochs, header) = match packet {
                    FeedPacket::Owned(packet) => {
                        (packet.pid, packet.source_epochs, packet.time_header())
                    }
                    FeedPacket::Compact(packet) => {
                        (packet.pid, packet.source_epochs, packet.time_header())
                    }
                };
                projector.project_header(pid, epochs, header, work, cancel)
            })();
            matches!(clock, Ok(Some(_)))
        });
        match (packet, clock?) {
            (Some(packet), Some(clock)) => T::packet(storage, packet, clock),
            _ => T::project(storage, FeedStep::Yield),
        }
    }

    /// The next selected track's carriage or refusal from track `at` on, if any
    /// is waiting.
    #[inline(never)]
    #[cold]
    fn next_track_update(&mut self, at: usize) -> Option<FeedStep> {
        let (index, pid, update) = self
            .pes_tracks
            .as_mut_slice()
            .iter_mut()
            .enumerate()
            .skip(at)
            .find_map(|(i, track)| track.update.take().map(|update| (i, track.pid(), update)))?;
        self.pes_updates_from = Some(TrackSlot::at(index + 1));
        Some(match update {
            TrackUpdate::Configuration(configuration) => FeedStep::Configuration(configuration),
            TrackUpdate::Refusal(error) => FeedStep::Refusal {
                track: TrackKey::Ts {
                    program: self.program.as_ref()?.id.get(),
                    pid,
                },
                error,
                source_event_ordinal: self.event_ordinal,
            },
        })
    }

    /// Ends the current entity: a segment reports its end, and the source's
    /// end starts draining the stream and every selected track.
    #[cold]
    fn end_entity<T: TsStepProjection>(
        &mut self,
        w: &mut WorkBudget,
        c: &AtomicBool,
        storage: &mut T::Storage,
    ) -> Result<T> {
        if self.life.drains() {
            return Err(Error::Invalid("TS repeated undrained entity End"));
        }
        if !matches!(self.entities, Entities::One) {
            if let Some(end) = self.stream.media_entity_end(&mut self.input, w, c)? {
                self.entities = Entities::AtEnd(end.clone());
                return T::project(storage, FeedStep::EntityEnd(end));
            }
            return T::project(storage, FeedStep::Yield);
        }
        if self.delivery.discovers_tracks()
            && self
                .program
                .as_ref()
                .is_none_or(|program| program.pcr_pid.is_none())
        {
            return Err(Error::Invalid("TS segment ended without an active PMT"));
        }
        self.stream.end_of_source()?;
        self.start_draining();
        for track in self.pes_tracks.as_mut_slice() {
            if let Some(observer) = track.observer.as_mut() {
                observer.end_of_source()?;
            }
        }
        self.pes_active = Some(TrackSlot::at(0));
        T::project(storage, FeedStep::Yield)
    }

    /// Refuses every selected track once an M2TS input loses its carrier grid.
    #[cold]
    fn refuse_after_lost_grid(&mut self) {
        self.binding = Binding::GridLost;
        for track in self.pes_tracks.as_mut_slice() {
            track.refuse(Error::Unsupported(
                "M2TS carrier grid lost during PES playback",
            ));
        }
        self.pes_updates_from = Some(TrackSlot::at(0));
    }

    // One function on purpose: the measured per-carrier loop, compiled once for a
    // player (`EngineStep`) and once per feed mode (`InPlace`, in which
    // `T::PROGRESSIVE` folds the mode tests). Its rare parts are the cold functions
    // around it.
    pub(crate) fn poll<T: TsStepProjection>(
        &mut self,
        w: &mut WorkBudget,
        c: &AtomicBool,
        storage: &mut T::Storage,
    ) -> Result<T> {
        if let Some(at) = self.pes_updates_from.take().map(TrackSlot::index)
            && self
                .pes_tracks
                .as_slice()
                .get(at..)
                .is_some_and(|tracks| tracks.iter().any(|track| track.update.is_some()))
            && let Some(event) = self.next_track_update(at)
        {
            return T::project(storage, event);
        }
        if self.pes_pending.is_some() {
            return self.project_pending_packet(w, c, storage);
        }
        while let Some(index) = self.pes_active.map(TrackSlot::index) {
            let Some(track) = self.pes_tracks.as_mut_slice().get_mut(index) else {
                self.pes_active = None;
                break;
            };
            if let Some(observer) = track.observer.as_mut() {
                let result = if observer.uses_compact_payloads() {
                    let step = if self.binding.is_bound() {
                        observer.poll_compact_payload_with_input(&self.input, w, c)
                    } else {
                        observer.poll_compact_payload(w, c)
                    };
                    step.map(|step| step.map(FeedPacket::Compact))
                } else {
                    let step = if self.binding.is_bound() {
                        observer.poll_with_input(&self.input, w, c)
                    } else {
                        observer.poll(w, c)
                    };
                    step.map(|step| step.map(FeedPacket::Owned))
                };
                match result {
                    Ok(ts::AssemblyStep::Output(packet)) => {
                        self.pes_pending = Some(packet);
                        if T::PROGRESSIVE || (!T::SEGMENT && self.delivery == Delivery::Program) {
                            return self.project_pending_packet(w, c, storage);
                        }
                        return T::project(storage, FeedStep::Yield);
                    }
                    Ok(ts::AssemblyStep::Yield) => return T::project(storage, FeedStep::Yield),
                    Ok(ts::AssemblyStep::NeedPayload | ts::AssemblyStep::Finished) => {}
                    Err(error @ (Error::Backpressure { .. } | Error::Cancelled)) => {
                        return Err(error);
                    }
                    Err(error) => {
                        track.refuse(error);
                        self.pes_updates_from = Some(TrackSlot::at(index));
                        self.pes_active = self.life.drains().then_some(TrackSlot::at(index + 1));
                        return T::project(storage, FeedStep::Yield);
                    }
                }
            }
            self.pes_active = self.life.drains().then_some(TrackSlot::at(index + 1));
        }
        let progressive = T::PROGRESSIVE;
        let feed_only = T::SEGMENT || progressive;
        if self.life.ended() {
            return T::project(storage, FeedStep::End);
        }
        if matches!(self.entities, Entities::AtEnd(_)) {
            return T::project(storage, FeedStep::AwaitEntity);
        }
        loop {
            if self.pending.is_none() {
                let step = if feed_only {
                    self.poll_feed_stream(w, c)
                } else {
                    self.stream.poll(&mut self.input, w, c)
                };
                if feed_only {
                    let omitted = self.stream.take_feed_omissions();
                    self.event_ordinal = self
                        .event_ordinal
                        .checked_add(omitted)
                        .ok_or(Error::Overflow)?;
                    self.suppressed_events += omitted;
                }
                match step? {
                    Step::Ready(e) => self.pending = Some(e),
                    Step::NeedInput(r) => return T::project(storage, FeedStep::NeedInput(r)),
                    Step::Yield => return T::project(storage, FeedStep::Yield),
                    Step::End(_) => return self.end_entity(w, c, storage),
                }
            }
            if (feed_only || !matches!(self.pending, Some(TraceEvent::Pes(_)))) && !w.try_charge(1)
            {
                return T::project(storage, FeedStep::Yield);
            }
            if let Some(TraceEvent::Diagnostic(fault)) = &self.pending
                && fault.breaks_packet_grid()
                && let Binding::Bound(context) = &self.binding
                && context.is_prefix()
            {
                self.refuse_after_lost_grid();
            }
            if matches!(
                self.pending,
                Some(TraceEvent::ProgramMap { active: true, .. } | TraceEvent::Pat(_))
            ) && self.adopt_table(feed_only)?
            {
                return T::project(storage, FeedStep::Yield);
            }
            // A feed consumes the payload carriers and the source facts its
            // observers need. The source parser still validates every carrier.
            if let Some(event) = self.pending.take_if(|event| {
                feed_only
                    && !matches!(
                        event,
                        TraceEvent::ProgramMap { active: true, .. } | TraceEvent::Diagnostic(_)
                    )
                    && !(progressive
                        && matches!(
                            event,
                            TraceEvent::Pat(_)
                                | TraceEvent::Continuity { .. }
                                | TraceEvent::Timeline { .. }
                        ))
            }) {
                let mut drained = true;
                match event {
                    TraceEvent::Transport(packet) => {
                        if let Some(index) = self.pes_tracks.index(packet.pid) {
                            let context = self.source_context();
                            drained = self.offer_transport(index, packet, context, w, c)?;
                        }
                    }
                    TraceEvent::Pes(_) if self.program.is_none() => {
                        return Err(Error::Invalid("TS PES before program discovery"));
                    }
                    TraceEvent::Finished => self.life.finish(),
                    _ => {}
                }
                self.event_ordinal = self.event_ordinal.checked_add(1).ok_or(Error::Overflow)?;
                self.suppressed_events += 1;
                // Return periodically for cancellation and event counting.
                if !drained
                    || self.life.ended()
                    || w.remaining() == 0
                    || self.suppressed_events >= Self::FEED_EVENT_QUANTUM
                {
                    return T::project(storage, FeedStep::Yield);
                }
                continue;
            }
            // A feed delivers only its rare table, clock and fault events whole.
            return if feed_only {
                self.deliver_feed_event(w, c, storage)
            } else {
                self.deliver_event(w, c, storage)
            };
        }
    }

    /// Adopts the pending PAT or active PMT: the program, the selected tracks and
    /// their observers, and the track facts. True while the PMT's next track
    /// still needs its observer, which leaves the event pending.
    #[cold]
    fn adopt_table(&mut self, feed_only: bool) -> Result<bool> {
        let Some(event) = self.pending.as_ref() else {
            return Ok(false);
        };
        if let TraceEvent::ProgramMap {
            map,
            active: true,
            configuration_epoch,
        } = event
        {
            let program = self.program_id()?;
            if map.streams.len() > MAXIMUM_TRACKS {
                return Err(Error::Limit {
                    requested: map.streams.len(),
                    maximum: MAXIMUM_TRACKS,
                });
            }
            if self.delivery.discovers_tracks() && self.pes_adopting == 0 {
                self.pes_tracks = self.discover_tracks(map)?;
            }
            if !matches!(self.binding, Binding::GridLost)
                && let Some(track) = self
                    .pes_tracks
                    .as_slice()
                    .get(usize::from(self.pes_adopting))
            {
                let observer = self.observer_for(track.selection, map, *configuration_epoch);
                let track = &mut self.pes_tracks.as_mut_slice()[usize::from(self.pes_adopting)];
                match observer {
                    Ok((mut observer, carriage)) => {
                        if let Binding::Bound(context) = &self.binding {
                            observer.bind_input(context, &self.input)?;
                        }
                        track.observer = Some(observer);
                        track.update = (self.delivery.discovers_tracks()
                            || track.selection.carriage == Carriage::AudioFromPmt)
                            .then_some(TrackUpdate::Configuration(AdmittedCarriage {
                                track: TrackKey::Ts {
                                    program,
                                    pid: track.pid(),
                                },
                                configuration_epoch: *configuration_epoch,
                                carriage,
                            }));
                    }
                    Err(error) => track.refuse(error),
                }
                self.pes_adopting += 1;
                if usize::from(self.pes_adopting) < self.pes_tracks.as_slice().len() {
                    return Ok(true);
                }
            }
            self.facts
                .try_reserve_exact(map.streams.len().saturating_sub(self.facts.len()))?;
            self.facts.clear();
            for e in map.streams.as_slice() {
                let observer = self
                    .pes_tracks
                    .index(e.pid)
                    .and_then(|i| self.pes_tracks.as_slice()[i].observer.as_ref());
                let kind = selected_track_kind(e, observer);
                self.facts
                    .try_push(TrackFact {
                        key: TrackKey::Ts {
                            program,
                            pid: e.pid,
                        },
                        kind,
                    })
                    .map_err(|e| e.error)?;
            }
            self.pes_adopting = 0;
            self.pes_updates_from = self
                .pes_tracks
                .as_slice()
                .iter()
                .position(|track| track.update.is_some())
                .map(TrackSlot::at);
            self.program
                .as_mut()
                .ok_or(Error::Internal("active PMT program"))?
                .pcr_pid = Some(map.pcr_pid);
        }
        if let TraceEvent::Pat(table) = event {
            if self.program.is_none() {
                let program = self.stream.selected_program().ok_or(Error::Invalid(
                    "demux clock requires a nonzero program number",
                ))?;
                if !feed_only {
                    self.source_pes_clock = Some(DemuxClock::new(program)?);
                }
                self.pes_clock = Some(DemuxClock::new(program)?);
                self.program = Some(Program::new(program)?);
            }
            self.program
                .as_mut()
                .ok_or(Error::Internal("PAT program"))?
                .tsid = Some(table.header.extension);
        }
        Ok(false)
    }

    /// Delivers the pending source event with its source and demux clocks,
    /// offering a transport packet to its track's observer first.
    #[inline(always)]
    fn deliver_event<T: TsStepProjection>(
        &mut self,
        w: &mut WorkBudget,
        c: &AtomicBool,
        storage: &mut T::Storage,
    ) -> Result<T> {
        // Taking the clocked event in place raises TS program instruction counts by up to 14.578%.
        let event = self
            .pending
            .as_ref()
            .ok_or(Error::Invalid("TS event missing"))?;
        let key = self.program.as_ref().and_then(|program| {
            Some(ClockKey {
                tsid: program.tsid?,
                program: program.id.get(),
                pcr_pid: program.pcr_pid?,
                epoch: match event {
                    TraceEvent::Pes(p) => p.epochs.clock,
                    _ => self.stream.source_epochs().clock,
                },
            })
        });
        let mut source_pts = None;
        let mut source_dts = None;
        let mut demux_clock = None;
        if let TraceEvent::Pes(pes) = event {
            if let Some(key) = key {
                source_pts = Some(source_timestamp(pes.header.pts_raw33, key, self.policy)?);
                source_dts = Some(source_timestamp(pes.header.dts_raw33, key, self.policy)?);
            }
            // The demux clock charges its own work and may yield, which leaves the
            // source event pending. No demux time is copied into the source fields.
            let projector = self
                .source_pes_clock
                .as_mut()
                .ok_or(Error::Invalid("TS PES before program discovery"))?;
            demux_clock = projector.project(pes, w, c)?;
            if demux_clock.is_none() {
                return T::project(storage, FeedStep::Yield);
            }
        }
        // Taking the source event follows completion of its clock projection.
        let event = self
            .pending
            .take()
            .ok_or(Error::Invalid("TS event missing"))?;
        if let TraceEvent::Transport(packet) = &event
            && let Some(index) = self.pes_tracks.index(packet.pid)
        {
            let context = self.source_context();
            let track = &mut self.pes_tracks.as_mut_slice()[index];
            if let Some(observer) = track.observer.as_mut() {
                // Keep one unit for delivery of the original source event.
                let ready = if w.remaining() >= 3 {
                    observer.append_ready_borrowed_continuation(
                        packet,
                        context,
                        &self.input,
                        w,
                        c,
                    )?
                } else {
                    ReadyContinuation::Unhandled
                };
                match ready {
                    ReadyContinuation::Buffered => {}
                    ReadyContinuation::Complete => self.pes_active = Some(TrackSlot::at(index)),
                    ReadyContinuation::Unhandled => match observer.push_borrowed(
                        packet,
                        context,
                        self.binding.is_bound().then_some(&self.input),
                    ) {
                        Ok(()) => self.pes_active = Some(TrackSlot::at(index)),
                        Err(error) => {
                            track.refuse(error);
                            self.pes_updates_from = Some(TrackSlot::at(index));
                        }
                    },
                }
            }
        }
        self.event_ordinal = self.event_ordinal.checked_add(1).ok_or(Error::Overflow)?;
        if matches!(event, TraceEvent::Finished) {
            self.life.finish();
        }
        T::project(
            storage,
            FeedStep::Event(TsEvent {
                source: event,
                source_pts,
                source_dts,
                demux_clock,
                clock_key: key,
            }),
        )
    }

    /// [`Self::deliver_event`] for a feed, which consumes its payload events and
    /// delivers only the rare ones whole.
    #[cold]
    fn deliver_feed_event<T: TsStepProjection>(
        &mut self,
        w: &mut WorkBudget,
        c: &AtomicBool,
        storage: &mut T::Storage,
    ) -> Result<T> {
        self.deliver_event(w, c, storage)
    }
}

#[cfg(test)]
mod projection_tests {
    use super::*;
    use crate::event::{EngineStep, Event};
    use feed::{FeedSignal, InPlace};
    use ts::compat::pes::DemuxTimeView;
    use ts::{
        SourceEpochs,
        clock::SourceTimePolicy,
        compat::pes::{ClockOrigin, TimestampOrigin},
    };

    #[test]
    fn ts_projection_preserves_source_clock_fields_and_refusal_ordinal() {
        let key = ClockKey {
            tsid: 3,
            program: 7,
            pcr_pid: 256,
            epoch: 11,
        };
        let event = TsEvent {
            source: TraceEvent::Timeline {
                program: key.program,
                clock_epoch: key.epoch,
            },
            source_pts: Some(
                source_timestamp(Some(9), key, SourceTimePolicy::RelativeEpochZero).unwrap(),
            ),
            source_dts: Some(source_timestamp(None, key, SourceTimePolicy::Unanchored).unwrap()),
            demux_clock: Some(DemuxTimeView {
                program: key.program,
                pid: 257,
                source_epochs: SourceEpochs {
                    clock: key.epoch,
                    configuration: 13,
                },
                source_pts_raw33: Some(9),
                source_dts_raw33: None,
                pts90: Some(-17),
                dts90: Some(-17),
                pts_origin: TimestampOrigin::SourcePts,
                dts_origin: TimestampOrigin::PtsOnlyCompatibility,
                origin: Some(ClockOrigin {
                    first_reference_raw90: 9,
                    interval_origin90: -26,
                }),
            }),
            clock_key: Some(key),
        };
        let expected = format!("{event:?}");
        let mut slot = None;
        let InPlace(signal) = InPlace::<true>::project(&mut slot, FeedStep::Event(event)).unwrap();
        assert!(matches!(signal, FeedSignal::Event));
        let step = slot.take().unwrap();
        assert_eq!(step.payload_bytes(), Some(0));
        let EngineStep::Event(Event::Ts(event)) = EngineStep::project(&mut (), step).unwrap()
        else {
            panic!("source event was not delivered");
        };
        assert_eq!(format!("{event:?}"), expected);

        let track = TrackKey::Ts {
            program: 7,
            pid: 257,
        };
        let error = Error::Unsupported("test carriage");
        let InPlace(signal) = InPlace::<true>::project(
            &mut slot,
            FeedStep::Refusal {
                track,
                error,
                source_event_ordinal: 109,
            },
        )
        .unwrap();
        assert!(matches!(signal, FeedSignal::Event));
        let step = slot.take().unwrap();
        assert_eq!(step.payload_bytes(), Some(0));
        assert!(
            matches!(EngineStep::project(&mut (), step), Ok(EngineStep::Event(Event::PesRefusal {
            track: actual_track, error: actual_error, source_event_ordinal: 109,
        })) if actual_track == track && actual_error == error)
        );
        assert_eq!(FeedStep::End.payload_bytes(), None);
        assert_eq!(FeedStep::AwaitEntity.payload_bytes(), None);
    }
}
