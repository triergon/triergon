//! The reader's step loop: polling the transport and admitting each source event to the lanes.
use super::lane::{FramedCopy, Lane, LaneStep, NoCause, PesRun, StorageScan};
use super::model::{ClockContext, PesSource, ProgramMapEvent, Shared, SourceEventKind};
use super::{
    AccessUnit, EntityTransition, FramedSource, ObservationKind, Packet, Reader, ReaderEvent,
    SourceEvent, Stream, Track, Transport, UnframedAudio, UnframedVideo, seek,
};
use crate::clock::ClockKey;
use crate::psi::stream_type;
use crate::stream::{CarrierObservation, FaultKind, TraceEvent, TransportStream};
use crate::transport::ContinuityOutcome;
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::container::{Event, ReaderStep, TrackId};
use triergon_core::{Backpressure, BudgetVec, Error, Result, SourceLocation, Step, WorkBudget};

/// A transport event on its way to the caller.
#[expect(
    clippy::large_enum_variant,
    reason = "an unshared event stays inline until it is shared or returned"
)]
pub(super) enum InFlight {
    /// No event is being admitted.
    Idle,
    /// Not shared yet. Carriers and ordinary continuity events stay here until they are returned.
    Raw { event: TraceEvent, step: RawStep },
    /// Shared and being admitted to the lanes.
    Source {
        source: SourceEvent,
        step: Admission,
    },
}

/// The work unit an unshared event pays next.
#[derive(Clone, Copy)]
pub(super) enum RawStep {
    /// Share the event, or start an inline one.
    Prepare,
    /// The begin unit of an inline event.
    Begin,
    /// The publish unit of an inline event.
    Publish,
}

/// How far a shared source event has been admitted to the lanes.
pub(super) enum Admission {
    /// Choose how the event is admitted.
    Begin,
    /// Keep or interrupt each lane from `index` on before a boundary, after publishing an
    /// unframed run the boundary ends, or drain them for `Finished`; then build lanes from
    /// `rebuild`.
    DrainAll {
        index: usize,
        /// Lanes kept so far; they are moved to the front.
        retained: usize,
        rebuild: Option<Shared<ProgramMapEvent>>,
        /// A drained lane holds an unfinished tail that needs a storage audit.
        deferred_fragment: bool,
    },
    /// A final framed unit's copy was refused while draining at logical EOF.
    FinalCopy {
        index: usize,
        deferred_fragment: bool,
        pressure: Backpressure,
    },
    /// Build or reuse the lane of stream `index` of `map`.
    Build {
        index: usize,
        map: Shared<ProgramMapEvent>,
    },
    /// Publish an unframed run and restart its lane before a new PES run or after a fault.
    Restart {
        index: usize,
        next: Option<PesSource>,
    },
    /// Queue the PES for lane `index`.
    Feed { index: usize, pes: PesSource },
    /// Audit storage for the unfinished tail of lane `index`, or of a later one.
    Fragments(usize),
    /// Publish the unfinished tail of lane `index`.
    FragmentOutput(usize),
    /// Commit the event and return it; `rebuilt` is the map the lanes were built from.
    Publish {
        rebuilt: Option<Shared<ProgramMapEvent>>,
    },
}

/// Lane work owed after a source event has been published.
pub(super) enum LaneWork {
    /// Nothing is owed.
    Idle,
    /// Push the published PES into `lane`.
    Push {
        lane: usize,
        source: PesSource,
        clock: ClockContext,
    },
    /// Report the lanes from this index on that have no framer for their stream.
    Unsupported(usize),
    /// Step this lane until it wants more payload.
    Step(usize),
    /// A refused framed-unit copy must be classified before retrying it.
    Copy { lane: usize, pressure: Backpressure },
}

/// What the step loop does next.
#[expect(
    clippy::large_enum_variant,
    reason = "returned by value in place, as an `Option<ReaderStep>` would be"
)]
enum Flow {
    /// Go round the loop again.
    Continue,
    /// Return this step to the caller.
    Return(ReaderStep<Reader>),
}

/// The outcome of one admission call.
#[expect(
    clippy::large_enum_variant,
    reason = "returned by value in place, as an `Option<ReaderStep>` would be"
)]
enum Admitted {
    /// The event stays in flight.
    Kept(Flow),
    /// The publish work unit is paid; `rebuilt` is the map the lanes were built from.
    Publish {
        rebuilt: Option<Shared<ProgramMapEvent>>,
    },
}

/// What one lane step produced.
#[expect(
    clippy::large_enum_variant,
    reason = "returned by value in place, as an `Option<ReaderStep>` would be"
)]
enum LaneOutput {
    /// A step for the caller.
    Ready(ReaderStep<Reader>),
    /// The lane holds an unfinished tail that waits for the storage audit.
    Deferred,
    /// The lane wants more payload or has ended.
    Done,
}

impl Reader {
    fn keeps_lane(&self, index: usize, source: &SourceEvent) -> bool {
        let SourceEventKind::ProgramMap(map) = &source.0 else {
            return false;
        };
        if !map.active {
            return false;
        }
        let lane = &self.run.lanes.as_slice()[index];
        if self.session.limits.probe_unlabelled_dts_core
            && lane.track.stream().stream_type == stream_type::PES_PRIVATE_DATA
            && lane.track.stream().descriptor_bytes.is_empty()
        {
            return false;
        }
        let old = lane.track.program_map();
        let new = &map.map;
        if old.pcr_pid != new.pcr_pid || old.header.extension != new.header.extension {
            return false;
        }
        // A version change alone still marks a source boundary. A changed
        // stream list can leave other routes continuous.
        if old.streams.len() == new.streams.len()
            && old
                .streams
                .iter()
                .zip(new.streams.iter())
                .all(|(old, new)| {
                    old.pid == new.pid
                        && old.stream_type == new.stream_type
                        && old.descriptor_bytes.as_ref() == new.descriptor_bytes.as_ref()
                })
        {
            return false;
        }
        let stream = lane.track.stream();
        if matches!(
            stream.stream_type,
            stream_type::PES_PRIVATE_DATA | stream_type::ATSC_AC3 | stream_type::ATSC_EAC3
        ) && old.program_descriptors.as_ref() != new.program_descriptors.as_ref()
        {
            return false;
        }
        new.streams
            .iter()
            .position(|entry| entry.pid == stream.pid)
            .and_then(|position| self.stream()?.route_state(position, stream.pid))
            .is_some_and(|(epochs, _)| {
                epochs.configuration == lane.track.epoch
                    && !matches!(lane.run, PesRun::Active(old, _) if old != epochs)
                    && !matches!(lane.run, PesRun::BeforeBoundary(_))
            })
    }

    pub(super) fn step_observing<const OBSERVING: bool>(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        mut observe: impl FnMut(CarrierObservation<'_>),
    ) -> Result<ReaderStep<Self>> {
        self.healthy()?;
        let result = loop {
            let result = if self.run.seek.is_empty() {
                self.advance::<OBSERVING, false>(work, cancel, &mut observe)
            } else {
                self.advance_seek(work, cancel)
            };
            if matches!(
                &result,
                Ok(Step::Backpressure(_)) | Err(Error::Backpressure { .. })
            ) && self.run.seek_index.take().is_some()
            {
                self.run.storage = None;
                continue;
            }
            break result;
        };
        result.or_else(|error| {
            error.into_step().inspect_err(|&error| {
                if error != Error::Allocation {
                    self.stop(error);
                }
            })
        })
    }
    fn output(source: FramedSource) -> Event<Packet, ReaderEvent> {
        let kind = if source.0.recovered_adts {
            ObservationKind::RecoveredAdts
        } else {
            match source.access_unit() {
                AccessUnit::DvbSubtitle(unit) if unit.truncated => {
                    ObservationKind::DvbSubtitlePrefix
                }
                AccessUnit::IncompleteAudio { .. } => ObservationKind::IncompleteAudio,
                AccessUnit::AdtsFragment(_) => ObservationKind::AdtsFragment,
                AccessUnit::Video(unit) if !unit.has_vcl => ObservationKind::VideoHeaders,
                _ => return Event::Packet(Packet(source)),
            }
        };
        Event::Other(ReaderEvent::FramedObservation { kind, source })
    }
    fn is_inline_source(event: &TraceEvent) -> bool {
        matches!(
            event,
            TraceEvent::Transport(_)
                | TraceEvent::Continuity {
                    outcome: ContinuityOutcome::First | ContinuityOutcome::Continuous,
                    ..
                }
        )
    }
    /// The reader event of an event [`Self::is_inline_source`] accepted.
    // An `InFlight` variant holding only these two events measured +0.78% (AC-3 carriage): the
    // event's moves in `share_raw` and the step loop are copied inline instead of by `memcpy`.
    fn inline_source(&mut self, event: TraceEvent) -> Flow {
        let event = match event {
            TraceEvent::Transport(packet) => ReaderEvent::Transport(packet),
            TraceEvent::Continuity {
                pid,
                outcome: outcome @ (ContinuityOutcome::First | ContinuityOutcome::Continuous),
            } => ReaderEvent::Continuity { pid, outcome },
            event => {
                self.run.flight = InFlight::Raw {
                    event,
                    step: RawStep::Prepare,
                };
                return Flow::Continue;
            }
        };
        Flow::Return(Step::Ready(Event::Other(event)))
    }
    fn lane_step(
        &mut self,
        index: usize,
        draining: bool,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<LaneOutput> {
        let delivery =
            self.run
                .seek
                .as_slice()
                .first()
                .map_or(seek::PictureDelivery::Full, |seek| {
                    seek.picture_delivery(TrackId(
                        self.run.lanes.as_slice()[index].track.stream().pid.into(),
                    ))
                });
        let ready = |event| Ok(LaneOutput::Ready(Step::Ready(Event::Other(event))));
        loop {
            match self.run.lanes.as_mut_slice()[index].step(draining, delivery, work, cancel)? {
                LaneStep::PictureProbe(picture) => self.observe_seek_picture(picture)?,
                LaneStep::Packet(packet) => {
                    return Ok(LaneOutput::Ready(Step::Ready(Self::output(packet))));
                }
                LaneStep::UnframedVideo(data) => {
                    return ready(ReaderEvent::UnframedVideo(UnframedVideo {
                        data,
                        carriage: (),
                        ended_by: None,
                    }));
                }
                LaneStep::LatmPes(packet) => return ready(ReaderEvent::LatmPes(packet)),
                LaneStep::UnframedAudio(data, carriage) => {
                    return ready(ReaderEvent::UnframedAudio(UnframedAudio {
                        data,
                        carriage,
                        ended_by: None,
                    }));
                }
                LaneStep::Yield => return Ok(LaneOutput::Ready(Step::Yield)),
                LaneStep::DeferredFragment => return Ok(LaneOutput::Deferred),
                LaneStep::End | LaneStep::NeedPayload => return Ok(LaneOutput::Done),
            }
        }
    }

    // One loop per observer, kept out of line so each carrier event is built in the caller's
    // return slot. Only the transport poll and the inline fast return depend on the observer;
    // admission and lane work are compiled once.
    #[inline(never)]
    pub(super) fn advance<const OBSERVING: bool, const SEEKING: bool>(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        mut observe: impl FnMut(CarrierObservation<'_>),
    ) -> Result<ReaderStep<Self>> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if work.remaining() == 0 {
                return Ok(Step::Yield);
            }
            if !matches!(self.run.flight, InFlight::Idle) {
                // Stepping the work in place measured 0.6–1.1% more instructions than moving it out.
                let flow = match std::mem::replace(&mut self.run.flight, InFlight::Idle) {
                    InFlight::Idle => Flow::Continue,
                    InFlight::Raw { event, step } => {
                        self.share_raw(event, step, work, cancel, SEEKING)?
                    }
                    InFlight::Source { source, step } => {
                        self.admit(source, step, work, cancel, SEEKING)?
                    }
                };
                match flow {
                    Flow::Continue => continue,
                    Flow::Return(step) => return Ok(step),
                }
            }
            if !matches!(self.run.lane_work, LaneWork::Idle) {
                match self.run_lane_work(work, cancel)? {
                    Flow::Continue => continue,
                    Flow::Return(step) => return Ok(step),
                }
            }
            if let super::Ending::Finished(at) = self.run.ending {
                return Ok(Step::End(at));
            }
            let Transport::Reading {
                input,
                stream: Stream::Open(stream),
            } = &mut self.run.transport
            else {
                return Err(Error::Internal(
                    "MPEG-TS source polling without an open transport",
                ));
            };
            let mut observed = false;
            let result = stream.poll_observing::<OBSERVING>(input, work, cancel, |event| {
                observed = true;
                observe(event);
            });
            if observed {
                self.run.storage = None;
            }
            let step = match result {
                Err(error @ Error::Backpressure { .. }) => {
                    self.audit_pes_growth(error, work, cancel)?
                }
                result => {
                    // Any transport progress ends the snapshot used for the audit.
                    self.run.storage = None;
                    result?
                }
            };
            match step {
                // Prepare, begin and publish can share a grant for events that
                // require no additional state or storage.
                Step::Ready(TraceEvent::Transport(packet)) if work.remaining() >= 3 => {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(Error::Cancelled);
                    }
                    work.take(3);
                    return Ok(Step::Ready(Event::Other(ReaderEvent::Transport(packet))));
                }
                Step::Ready(TraceEvent::Continuity {
                    pid,
                    outcome: outcome @ (ContinuityOutcome::First | ContinuityOutcome::Continuous),
                }) if work.remaining() >= 3 => {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(Error::Cancelled);
                    }
                    work.take(3);
                    return Ok(Step::Ready(Event::Other(ReaderEvent::Continuity {
                        pid,
                        outcome,
                    })));
                }
                Step::Ready(event) => {
                    // Admit the event now unless the loop head would stop first.
                    if cancel.load(Ordering::Relaxed) || work.remaining() == 0 {
                        self.run.flight = InFlight::Raw {
                            event,
                            step: RawStep::Prepare,
                        };
                        continue;
                    }
                    match self.share_raw(event, RawStep::Prepare, work, cancel, SEEKING)? {
                        Flow::Continue => continue,
                        Flow::Return(step) => return Ok(step),
                    }
                }
                Step::NeedInput(request) => {
                    if request.maximum == 0
                        && self
                            .run
                            .seek_entities
                            .as_deref()
                            .and_then(|plan| plan.next())
                            .is_some()
                    {
                        self.finish(request.source, request.token)?;
                        continue;
                    }
                    return Ok(Step::NeedInput(request));
                }
                Step::Yield => return Ok(Step::Yield),
                Step::End(location) => {
                    if let Flow::Return(step) = self.end_entity(location, work, cancel)? {
                        return Ok(step);
                    }
                }
            }
        }
    }

    /// Shares a transport event that needs storage and begins admitting it, or moves an inline one
    /// through its begin and publish work units. The event is back in flight unless it was
    /// returned.
    fn share_raw(
        &mut self,
        event: TraceEvent,
        mut step: RawStep,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        seeking: bool,
    ) -> Result<Flow> {
        if let RawStep::Prepare = step {
            if !work.try_charge(1) {
                self.run.flight = InFlight::Raw { event, step };
                return Ok(Flow::Return(Step::Yield));
            }
            if !Self::is_inline_source(&event) {
                let source = match SourceEvent::try_share(event, &self.session.pool) {
                    Ok(source) => source,
                    Err(triergon_core::Refused {
                        error,
                        value: event,
                    }) => {
                        let error = match &event {
                            // Return the permanent limit directly when a
                            // shared diagnostic would exceed the budget.
                            TraceEvent::Diagnostic(fault)
                                if matches!(
                                    error,
                                    Error::Backpressure { .. } | Error::Limit { .. }
                                ) && fault.kind == FaultKind::Pes
                                    && matches!(fault.error, Error::Limit { .. }) =>
                            {
                                fault.error
                            }
                            _ => error,
                        };
                        self.run.flight = InFlight::Raw { event, step };
                        return Err(error);
                    }
                };
                // Begin admitting it now unless the loop head would stop first.
                if cancel.load(Ordering::Relaxed) || work.remaining() == 0 {
                    self.run.flight = InFlight::Source {
                        source,
                        step: Admission::Begin,
                    };
                    return Ok(Flow::Continue);
                }
                return self.admit(source, Admission::Begin, work, cancel, seeking);
            }
            step = RawStep::Begin;
        }
        // Inline source events keep the original begin and publish
        // work boundaries.
        if !work.try_charge(1) {
            self.run.flight = InFlight::Raw { event, step };
            return Ok(Flow::Return(Step::Yield));
        }
        if let RawStep::Begin = step {
            self.run.flight = InFlight::Raw {
                event,
                step: RawStep::Publish,
            };
            return Ok(Flow::Continue);
        }
        if seeking {
            return Ok(Flow::Continue);
        }
        Ok(self.inline_source(event))
    }

    /// Admits `source` to the lanes from `step` on and publishes it. Unless it is published, the
    /// event is back in flight, also after an error.
    fn admit(
        &mut self,
        source: SourceEvent,
        mut step: Admission,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        seeking: bool,
    ) -> Result<Flow> {
        match self.admission(&source, &mut step, work, cancel) {
            Ok(Admitted::Publish { rebuilt }) => Ok(self.publish(source, rebuilt, seeking)),
            Ok(Admitted::Kept(flow)) => {
                self.run.flight = InFlight::Source { source, step };
                Ok(flow)
            }
            Err(error) => {
                self.run.flight = InFlight::Source { source, step };
                Err(error)
            }
        }
    }

    /// Runs one resumable admission phase, then queueing and the publish work unit when the
    /// phase leads to them under the same grant.
    fn admission(
        &mut self,
        source: &SourceEvent,
        step: &mut Admission,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Admitted> {
        let keep = |flow| Ok(Admitted::Kept(flow));
        let yielded = || Ok(Admitted::Kept(Flow::Return(Step::Yield)));
        let ready = |event| {
            Ok(Admitted::Kept(Flow::Return(Step::Ready(Event::Other(
                event,
            )))))
        };
        match step {
            Admission::Begin => {
                if !work.try_charge(1) {
                    return yielded();
                }
                let (next, interrupted) = self.begin(source);
                *step = next;
                if let Some(event) = interrupted {
                    return ready(event);
                }
            }
            Admission::DrainAll {
                index,
                retained,
                rebuild,
                deferred_fragment,
            } => {
                if *index < self.run.lanes.len() {
                    if matches!(
                        source.event(),
                        super::SourceEventView::Other(TraceEvent::Finished)
                    ) {
                        match self.lane_step(*index, true, work, cancel) {
                            Ok(LaneOutput::Ready(step)) => return keep(Flow::Return(step)),
                            Ok(LaneOutput::Deferred) => *deferred_fragment = true,
                            Ok(LaneOutput::Done) => (),
                            Err(Error::Backpressure(pressure))
                                if self.run.lanes.as_slice()[*index].copies_framed_video() =>
                            {
                                *step = Admission::FinalCopy {
                                    index: *index,
                                    deferred_fragment: *deferred_fragment,
                                    pressure,
                                };
                                return keep(Flow::Continue);
                            }
                            Err(error) => return Err(error),
                        }
                    } else {
                        if self.ends_unframed_run(*index, source) {
                            return self.publish_unframed_run(*index, source, work, cancel);
                        }
                        if !work.try_charge(1) {
                            return yielded();
                        }
                        if let Some(event) = self.keep_or_interrupt(*index, retained, source) {
                            *index += 1;
                            return ready(event);
                        }
                    }
                    *index += 1;
                    return keep(Flow::Continue);
                }
                if matches!(
                    source.event(),
                    super::SourceEventView::Other(TraceEvent::Finished)
                ) {
                    if *deferred_fragment {
                        // No transport or framer can produce more bytes.
                        // Release opaque parser storage before auditing
                        // the remaining owners for fragment publication.
                        self.release_transport();
                        self.run.boundary = None;
                        *step = Admission::Fragments(0);
                        return keep(Flow::Continue);
                    }
                } else {
                    self.run.boundary = Some(source.clone());
                    self.run.lanes.truncate(*retained);
                    self.run.staged_tracks.clear();
                }
                *step = match rebuild.take() {
                    Some(map) => Admission::Build { index: 0, map },
                    None => Admission::Publish { rebuilt: None },
                };
            }
            Admission::FinalCopy {
                index,
                deferred_fragment,
                pressure,
            } => {
                if let Err(error) = self.audit_framed_copy(Some(source), *pressure, work, cancel) {
                    *step = Admission::DrainAll {
                        index: *index,
                        retained: 0,
                        rebuild: None,
                        deferred_fragment: *deferred_fragment,
                    };
                    return Err(error);
                }
                return yielded();
            }
            Admission::Build { index, map } => {
                if *index < map.map.streams.len() {
                    if !work.try_charge(1) {
                        return yielded();
                    }
                    self.build_lane(*index, map)?;
                    *index += 1;
                } else {
                    self.run.lane_work = LaneWork::Unsupported(0);
                    *step = match std::mem::replace(step, Admission::Begin) {
                        Admission::Build { map, .. } => Admission::Publish { rebuilt: Some(map) },
                        other => other,
                    };
                }
            }
            Admission::Restart { index, next } => {
                let index = *index;
                if self.ends_unframed_run(index, source) {
                    return self.publish_unframed_run(index, source, work, cancel);
                }
                if !work.try_charge(1) {
                    return yielded();
                }
                let interrupted = self.restart_lane(index, source)?;
                *step = match next.take() {
                    Some(pes) => Admission::Feed { index, pes },
                    None => Admission::Publish { rebuilt: None },
                };
                if let Some(event) = interrupted {
                    return ready(event);
                }
            }
            Admission::Fragments(index) => {
                let index = *index;
                if index == self.run.lanes.len() {
                    *step = Admission::Publish { rebuilt: None };
                } else if self.run.lanes.as_slice()[index].has_incomplete() {
                    if !self.audit_fragment(index, source, work, cancel)? {
                        return yielded();
                    }
                    *step = Admission::FragmentOutput(index);
                } else {
                    if !work.try_charge(1) {
                        return yielded();
                    }
                    *step = Admission::Fragments(index + 1);
                }
            }
            Admission::FragmentOutput(index) => {
                if let LaneOutput::Ready(output) = self.lane_step(*index, true, work, cancel)? {
                    return keep(Flow::Return(output));
                }
                *step = Admission::Fragments(*index + 1);
            }
            Admission::Feed { .. } | Admission::Publish { .. } => (),
        }
        self.commit_admission(step, work, cancel)
    }

    /// Queue the admitted PES and publish the source event within this grant.
    fn commit_admission(
        &mut self,
        step: &mut Admission,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Admitted> {
        // Source admission can advance through queueing and publication
        // under the same grant. Each phase remains resumable.
        if let Admission::Feed { index, pes } = step {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if !work.try_charge(1) {
                return Ok(Admitted::Kept(Flow::Return(Step::Yield)));
            }
            self.feed(*index, pes)?;
            *step = Admission::Publish { rebuilt: None };
        }
        if let Admission::Publish { rebuilt } = step {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if !work.try_charge(1) {
                return Ok(Admitted::Kept(Flow::Return(Step::Yield)));
            }
            return Ok(Admitted::Publish {
                rebuilt: rebuilt.take(),
            });
        }
        Ok(Admitted::Kept(Flow::Continue))
    }

    /// Chooses how `source` is admitted, and returns the PES it interrupts when its lane's run
    /// began before a boundary.
    fn begin(&mut self, source: &SourceEvent) -> (Admission, Option<ReaderEvent>) {
        let drain = |rebuild| Admission::DrainAll {
            index: 0,
            retained: 0,
            rebuild,
            deferred_fragment: false,
        };
        let publish = Admission::Publish { rebuilt: None };
        let lane_of = |reader: &Self, pid: u16| {
            reader
                .run
                .lanes
                .as_slice()
                .iter()
                .position(|lane| lane.track.stream().pid == pid)
        };
        let fault_lane = |index| Admission::Restart { index, next: None };
        let next =
            match &source.0 {
                SourceEventKind::Pat(table) => {
                    self.run.tsid = Some(table.header.extension);
                    if self.run.map.is_some()
                        && !self.stream().is_some_and(TransportStream::has_active_map)
                    {
                        drain(None)
                    } else {
                        publish
                    }
                }
                SourceEventKind::ProgramMap(map)
                    if map.active
                        && self.run.map.as_ref().is_none_or(|old| {
                            old.configuration_epoch != map.configuration_epoch
                        }) =>
                {
                    drain(Some(map.clone()))
                }
                SourceEventKind::Pes(packet) => {
                    let pes = packet.pes();
                    let Some(index) = lane_of(self, pes.pid) else {
                        return (publish, None);
                    };
                    let lane = &mut self.run.lanes.as_mut_slice()[index];
                    if let PesRun::BeforeBoundary(start) = lane.run {
                        lane.run = PesRun::Idle;
                        if let Some(boundary) = &self.run.boundary
                            && pes
                                .header_source_ranges
                                .as_slice()
                                .first()
                                .is_some_and(|range| {
                                    range.entity == start.source && range.offset == start.offset
                                })
                        {
                            let event = ReaderEvent::InterruptedPes {
                                source: source.clone(),
                                boundary: boundary.clone(),
                            };
                            return (publish, Some(event));
                        }
                    }
                    match lane.run {
                        PesRun::Active(epochs, byte_run)
                            if epochs != pes.epochs || byte_run != pes.byte_run_epoch =>
                        {
                            Admission::Restart {
                                index,
                                next: Some(packet.clone()),
                            }
                        }
                        _ => Admission::Feed {
                            index,
                            pes: packet.clone(),
                        },
                    }
                }
                SourceEventKind::Other(other) => match &**other {
                    TraceEvent::Discontinuity { .. } | TraceEvent::Finished => drain(None),
                    TraceEvent::Timeline { .. } => drain(self.run.map.clone()),
                    TraceEvent::Continuity {
                        pid,
                        outcome: ContinuityOutcome::SignalledDiscontinuity,
                    } => lane_of(self, *pid).map_or(publish, fault_lane),
                    TraceEvent::Diagnostic(fault)
                        if matches!(
                            fault.kind,
                            FaultKind::Pes | FaultKind::Continuity | FaultKind::Transport
                        ) =>
                    {
                        if let Some(index) = fault.pid.and_then(|pid| lane_of(self, pid)) {
                            fault_lane(index)
                        } else if fault.pid.is_none() {
                            drain(self.run.map.clone())
                        } else {
                            publish
                        }
                    }
                    TraceEvent::Diagnostic(fault) if fault.kind == FaultKind::Program => {
                        drain(self.run.map.clone())
                    }
                    _ => publish,
                },
                SourceEventKind::ProgramMap(_) => publish,
            };
        (next, None)
    }

    /// Before a boundary, moves lane `index` to the kept prefix or reports its unpublished bytes
    /// as interrupted by `cause`.
    fn keep_or_interrupt(
        &mut self,
        index: usize,
        retained: &mut usize,
        cause: &SourceEvent,
    ) -> Option<ReaderEvent> {
        if self.keeps_lane(index, cause) {
            self.run.lanes.as_mut_slice().swap(index, *retained);
            *retained += 1;
            return None;
        }
        let lane = &self.run.lanes.as_slice()[index];
        lane.unpublished()
            .map(|elementary_range| ReaderEvent::Interrupted {
                track: lane.track.clone(),
                elementary_range,
                cause: cause.clone(),
            })
    }

    /// Builds or reuses the lane of stream `index` of the new program map.
    #[inline(never)]
    fn build_lane(&mut self, index: usize, source: &Shared<ProgramMapEvent>) -> Result<()> {
        let map = &source.map;
        self.run
            .lanes
            .try_reserve_exact(map.streams.len() - self.run.lanes.len())?;
        self.run
            .staged_tracks
            .try_reserve_exact(map.streams.len() - self.run.staged_tracks.len())?;
        // Remember the exact open PES in a reused route.
        // Physical offsets can restart in every entity.
        let stream = &map.streams.as_slice()[index];
        let (epochs, pending_header) = self
            .stream()
            .and_then(|transport| transport.route_state(index, stream.pid))
            .ok_or(Error::Internal("MPEG-TS track route missing"))?;
        let unlabelled_dts_core =
            self.session
                .limits
                .unlabelled_dts_core
                .is_some_and(|selection| {
                    selection.program == map.header.extension
                        && selection.pid == stream.pid
                        && stream.stream_type == stream_type::PES_PRIVATE_DATA
                        && stream.descriptor_bytes.is_empty()
                        && map.program_descriptors.is_empty()
                });
        let track = Track {
            source: source.clone(),
            // A PMT cannot have more entries than the 13-bit PID space.
            index: u16::try_from(index).map_err(|_| Error::Overflow)?,
            epoch: epochs.configuration,
            unlabelled_dts_core,
        };
        let retained = self.run.lanes.as_slice()[index..]
            .iter()
            .position(|lane| lane.track.stream().pid == track.stream().pid);
        let position = if let Some(retained) = retained {
            let position = index + retained;
            self.run.lanes.as_mut_slice()[position].track = track.clone();
            position
        } else {
            let frame = self.frames_track(track.stream().pid);
            let mut lane = Lane::new(
                &self.session.pool,
                track.clone(),
                self.session.limits,
                frame,
            )?;
            if let Some(start) = pending_header {
                lane.run = PesRun::BeforeBoundary(start);
            }
            let position = self.run.lanes.len();
            self.run.lanes.try_push(lane).map_err(|e| e.error)?;
            position
        };
        self.run.lanes.as_mut_slice().swap(index, position);
        self.run
            .staged_tracks
            .try_push(track)
            .map_err(|e| e.error)?;
        Ok(())
    }

    /// Replaces lane `index` with a fresh one, and returns its unpublished bytes as interrupted
    /// by `cause`.
    #[inline(never)]
    fn restart_lane(&mut self, index: usize, cause: &SourceEvent) -> Result<Option<ReaderEvent>> {
        let previous = &self.run.lanes.as_slice()[index];
        let track = previous.track.clone();
        let interrupted = previous
            .unpublished()
            .map(|elementary_range| ReaderEvent::Interrupted {
                track: track.clone(),
                elementary_range,
                cause: cause.clone(),
            });
        let frame = self.frames_track(track.stream().pid);
        let mut lane = Lane::new(&self.session.pool, track, self.session.limits, frame)?;
        // A clock fault can restart framing while the transport
        // still holds the PES that began before the program change.
        if let PesRun::BeforeBoundary(start) = previous.run
            && self
                .stream()
                .and_then(|stream| stream.route_state(index, lane.track.stream().pid))
                .is_some_and(|(_, pending)| pending == Some(start))
        {
            lane.run = previous.run;
        }
        if self.session.limits.probe_unlabelled_dts_core {
            self.run.tracks.as_mut_slice()[index] = lane.track.clone();
        }
        self.run.lanes.as_mut_slice()[index] = lane;
        Ok(interrupted)
    }

    /// Whether `cause` ends an unframed run that lane `index` holds, so that the run is
    /// published before the lane restarts. A discontinuity the caller declares flushes the
    /// lane instead, and a program map that keeps the lane continues its run.
    // Out of line and small: a test written into the arms of `admission`, or a call that
    // returns the step, measured +0.05% to +0.2% on access-unit workloads without a fault.
    #[cold]
    #[inline(never)]
    fn ends_unframed_run(&self, index: usize, cause: &SourceEvent) -> bool {
        self.run.lanes.as_slice()[index].holds_unframed_run()
            && !matches!(
                cause.event(),
                super::SourceEventView::Other(TraceEvent::Discontinuity { .. })
            )
            && !self.keeps_lane(index, cause)
    }

    /// Runs lane `index` as at the end of the source until its unframed run is copied and
    /// returned, with `cause` as what ended it. The event stays in flight meanwhile.
    ///
    /// The copy starts without a storage audit. When the pool refuses it, the audit of
    /// everything the reader owns decides the class: `Limit` when the run can never fit
    /// beside it, `Backpressure` when output the caller holds is in the way.
    #[cold]
    #[inline(never)]
    fn publish_unframed_run(
        &mut self,
        index: usize,
        cause: &SourceEvent,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Admitted> {
        let step = match self.lane_step(index, true, work, cancel) {
            Err(error @ Error::Backpressure(_))
                if self.run.lanes.as_slice()[index].copies_unaudited() =>
            {
                return self.audit_unframed_run(index, cause, error, work, cancel);
            }
            step => step?,
        };
        Ok(Admitted::Kept(match step {
            LaneOutput::Ready(mut step) => {
                if let Step::Ready(Event::Other(
                    ReaderEvent::UnframedVideo(UnframedVideo { ended_by, .. })
                    | ReaderEvent::UnframedAudio(UnframedAudio { ended_by, .. }),
                )) = &mut step
                {
                    *ended_by = Some(cause.clone());
                }
                Flow::Return(step)
            }
            LaneOutput::Deferred => {
                self.run.lanes.as_mut_slice()[index].copy_fragment_unaudited();
                Flow::Continue
            }
            // The lane has nothing to return for the run: leave what it holds to the
            // restart, which reports it as interrupted.
            LaneOutput::Done => {
                self.run.lanes.as_mut_slice()[index].abandon_unframed_run();
                Flow::Continue
            }
        }))
    }

    /// Audits what the reader owns inside the stream for the run of lane `index` that the
    /// pool refused, so that the next copy attempt sees the run's whole peak. A stream that
    /// holds table work in progress returns the refusal, `pressure`, as it is.
    #[cold]
    #[inline(never)]
    fn audit_unframed_run(
        &mut self,
        index: usize,
        cause: &SourceEvent,
        pressure: Error,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Admitted> {
        let scan = match self.run.storage.take() {
            Some(scan) if scan.is_in_stream() => Some(scan),
            _ => StorageScan::in_stream(self, Some(cause))?,
        };
        let Some(mut scan) = scan else {
            return Err(pressure);
        };
        if !scan.step(self, cause, work, cancel)? {
            self.run.storage = Some(scan);
            return Ok(Admitted::Kept(Flow::Return(Step::Yield)));
        }
        self.run.lanes.as_mut_slice()[index].set_reader_storage(scan.bytes())?;
        Ok(Admitted::Kept(Flow::Continue))
    }

    /// Audits a refused copy at the instant the allocation failed. The work slot
    /// holds the refusal until the audit can distinguish caller pressure from a limit.
    #[cold]
    #[inline(never)]
    fn audit_framed_copy(
        &mut self,
        cause: Option<&SourceEvent>,
        pressure: Backpressure,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let scan = match self.run.storage.take() {
            Some(scan) if scan.is_in_stream() => Some(scan),
            _ => StorageScan::in_stream(self, cause)?,
        };
        let Some(mut scan) = scan else {
            return Err(Error::Backpressure(pressure));
        };
        if !scan.step(self, FramedCopy(cause), work, cancel)? {
            self.run.storage = Some(scan);
            return Ok(());
        }
        let required = scan
            .bytes()
            .checked_add(pressure.requested)
            .ok_or(Error::Overflow)?;
        let maximum = self.session.pool.limit();
        Err(if required > maximum {
            crate::limit(required, maximum)
        } else {
            Error::Backpressure(pressure)
        })
    }

    /// Audits the storage the unfinished tail of lane `index` may use; `false` when the audit
    /// yields.
    #[inline(never)]
    fn audit_fragment(
        &mut self,
        index: usize,
        finished: &SourceEvent,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        let mut storage = match self.run.storage.take() {
            Some(storage) => storage,
            None => StorageScan::new(self, finished)?,
        };
        if !storage.step(self, NoCause, work, cancel)? {
            self.run.storage = Some(storage);
            return Ok(false);
        }
        self.run.lanes.as_mut_slice()[index].set_reader_storage(storage.bytes())?;
        Ok(true)
    }

    /// Queues the PES of `source` for lane `index` with its clock.
    fn feed(&mut self, index: usize, source: &PesSource) -> Result<()> {
        let pes = source.pes();
        let track = &self.run.lanes.as_slice()[index].track;
        let key = ClockKey {
            tsid: self
                .run
                .tsid
                .ok_or(Error::Internal("MPEG-TS PES before PAT"))?,
            program: track.program(),
            pcr_pid: track.program_map().pcr_pid,
            epoch: pes.epochs.clock,
        };
        let clock = ClockContext {
            key,
            quarantined: self
                .stream()
                .is_some_and(TransportStream::clock_is_quarantined),
        };
        self.run.lane_work = LaneWork::Push {
            lane: index,
            source: source.clone(),
            clock,
        };
        Ok(())
    }

    /// Commits the effects of `source` and returns it, unless a seek replay withholds it.
    fn publish(
        &mut self,
        source: SourceEvent,
        rebuilt: Option<Shared<ProgramMapEvent>>,
        seeking: bool,
    ) -> Flow {
        if let Some(map) = rebuilt {
            self.run.map = Some(map);
            self.run.tracks = std::mem::replace(
                &mut self.run.staged_tracks,
                BudgetVec::new(&self.session.pool),
            );
        }
        match source.event() {
            super::SourceEventView::Pat(_)
                if !self.stream().is_some_and(TransportStream::has_active_map) =>
            {
                self.run.map = None;
                self.run.tracks.clear();
                self.run.boundary = None;
            }
            super::SourceEventView::Other(TraceEvent::Discontinuity { .. }) => {
                self.run.map = None;
                self.run.tracks.clear();
                self.run.tsid = None;
                self.run.boundary = None;
            }
            super::SourceEventView::Other(TraceEvent::Finished) => {
                if let super::Ending::Ended(at) = self.run.ending {
                    self.run.ending = super::Ending::Finished(at);
                }
            }
            _ => (),
        }
        if seeking && !self.run.seek.as_slice()[0].publishes_source(source.event()) {
            return Flow::Continue;
        }
        Flow::Return(Step::Ready(Event::Other(ReaderEvent::Source(source))))
    }

    /// Pushes a queued PES into its lane, reports unsupported lanes after a rebuild, or steps the
    /// active lane. The work stays owed unless it is done, also after an error.
    fn run_lane_work(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<Flow> {
        // Stepping the work in place measured 0.6–1.1% more instructions than moving it out.
        match std::mem::replace(&mut self.run.lane_work, LaneWork::Idle) {
            LaneWork::Idle => Ok(Flow::Continue),
            LaneWork::Push {
                lane,
                source,
                clock,
            } => {
                let track_lane = &mut self.run.lanes.as_mut_slice()[lane];
                let probing =
                    self.session.limits.probe_unlabelled_dts_core && track_lane.is_probing_dts();
                match track_lane.push(source, clock, work) {
                    Ok(None) => {
                        self.run.lane_work = LaneWork::Step(lane);
                        if self.session.limits.probe_unlabelled_dts_core {
                            if probing && let Some(error) = track_lane.unsupported {
                                return Ok(Flow::Return(Step::Ready(Event::Other(
                                    ReaderEvent::Unsupported {
                                        track: track_lane.track.clone(),
                                        error,
                                    },
                                ))));
                            }
                            let published = &mut self.run.tracks.as_mut_slice()[lane];
                            if published.unlabelled_dts_core != track_lane.track.unlabelled_dts_core
                            {
                                *published = track_lane.track.clone();
                            }
                        }
                        Ok(Flow::Continue)
                    }
                    Ok(Some(source)) => {
                        self.run.lane_work = LaneWork::Push {
                            lane,
                            source,
                            clock,
                        };
                        Ok(Flow::Return(Step::Yield))
                    }
                    Err(refused) => {
                        self.run.lane_work = LaneWork::Push {
                            lane,
                            source: refused.value,
                            clock,
                        };
                        Err(refused.error)
                    }
                }
            }
            LaneWork::Unsupported(index) => {
                if !work.try_charge(1) {
                    self.run.lane_work = LaneWork::Unsupported(index);
                    return Ok(Flow::Return(Step::Yield));
                }
                if index + 1 < self.run.lanes.len() {
                    self.run.lane_work = LaneWork::Unsupported(index + 1);
                }
                if let Some(lane) = self.run.lanes.as_slice().get(index)
                    && let Some(error) = lane.unsupported
                    && !lane.is_probing_dts()
                {
                    return Ok(Flow::Return(Step::Ready(Event::Other(
                        ReaderEvent::Unsupported {
                            track: lane.track.clone(),
                            error,
                        },
                    ))));
                }
                Ok(Flow::Continue)
            }
            LaneWork::Step(lane) => match self.lane_step(lane, false, work, cancel) {
                Ok(LaneOutput::Ready(step)) => {
                    self.run.lane_work = LaneWork::Step(lane);
                    Ok(Flow::Return(step))
                }
                Ok(LaneOutput::Deferred | LaneOutput::Done) => Ok(Flow::Continue),
                Err(Error::Backpressure(pressure))
                    if self.run.lanes.as_slice()[lane].copies_framed_video() =>
                {
                    self.run.lane_work = LaneWork::Copy { lane, pressure };
                    Ok(Flow::Continue)
                }
                Err(error) => {
                    self.run.lane_work = LaneWork::Step(lane);
                    Err(error)
                }
            },
            LaneWork::Copy { lane, pressure } => {
                if let Err(error) = self.audit_framed_copy(None, pressure, work, cancel) {
                    self.run.lane_work = LaneWork::Step(lane);
                    return Err(error);
                }
                self.run.lane_work = LaneWork::Copy { lane, pressure };
                Ok(Flow::Return(Step::Yield))
            }
        }
    }

    /// Continues with the queued next entity, or records the logical end of the source.
    #[inline(never)]
    fn end_entity(
        &mut self,
        location: SourceLocation,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Flow> {
        let Transport::Reading {
            input,
            stream: Stream::Open(stream),
        } = &mut self.run.transport
        else {
            return Err(Error::Internal(
                "MPEG-TS entity ended without an open transport",
            ));
        };
        if let super::Ending::Continues(next) = self.run.ending {
            let Some(end) = stream.media_entity_end(input, work, cancel)? else {
                return Ok(Flow::Return(Step::Yield));
            };
            if next.transition == EntityTransition::Discontinuity {
                stream.discontinuity()?;
            }
            input.continue_source(next.source, next.capabilities)?;
            end.validate_continuation(input)?;
            self.run.source = next.source;
            self.run.caps = next.capabilities;
            self.run.ending = super::Ending::Open;
        } else {
            stream.end_of_source()?;
            self.run.ending = super::Ending::Ended(location);
        }
        Ok(Flow::Continue)
    }

    #[cold]
    fn audit_pes_growth(
        &mut self,
        error: Error,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<TraceEvent>> {
        let floor = match self.stream() {
            Some(stream) => stream.blocked_pes_growth_floor()?,
            None => None,
        };
        let Some(floor) = floor else {
            self.run.storage = None;
            return Err(error);
        };
        let mut scan = match self.run.storage.take() {
            Some(scan) => scan,
            None => StorageScan::pes_growth(self, floor)?,
        };
        if !scan.step(self, NoCause, work, cancel)? {
            self.run.storage = Some(scan);
            return Ok(Step::Yield);
        }
        if scan.bytes() > self.session.pool.limit() {
            if !work.try_charge(1) {
                self.run.storage = Some(scan);
                return Ok(Step::Yield);
            }
            let limit = crate::limit(scan.bytes(), self.session.pool.limit());
            let Transport::Reading {
                stream: Stream::Open(stream),
                ..
            } = &mut self.run.transport
            else {
                return Err(error);
            };
            return Ok(Step::Ready(stream.refuse_blocked_pes_growth(limit)));
        }
        self.run.storage = Some(scan);
        Err(error)
    }
}
