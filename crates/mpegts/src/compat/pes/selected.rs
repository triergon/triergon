//! Source event routing for recovery scoped to one elementary stream.
use super::{
    DemuxClock, DemuxScope, DemuxTimeView, DiagnosticTimeView, MalformedInputCompletion,
    MalformedSourceDisposition, MalformedSourceEvent, NoPacketsConfirmation,
    PROGRAM_LEVEL_READER_REQUIRED, PesFaultKind, PesFaultPacket, RecoveredPes, SourceContext,
    TransportFaultRecovery, TransportTailConfirmation,
};
use crate::pes::PesHeader;
use crate::stream::{FaultKind, MediaEntityEnd, ObservedTrace, TraceEvent};
use crate::{AssemblyStep, ParseLimits, SourceEpochs};
use std::sync::atomic::AtomicBool;
use triergon_core::{Error, InputCursor, Result, WorkBudget};

const PCR_ENCODING: Error = PesFaultKind::PcrEncoding.source_error();
const OPCR_WITHOUT_PCR: Error = PesFaultKind::OpcrWithoutPcr.source_error();
const TIMESTAMP_MARKERS: Error = PesFaultKind::TimestampMarkers.source_error();
const FORBIDDEN_TIME_FLAGS: Error = PesFaultKind::ForbiddenTimeFlags.source_error();

/// An independently clocked compatible PES recovery of one selected program.
/// A PMT binds the observer, and source events supply the recovery witnesses
/// for clocks, diagnostics and the terminal carrier.
#[derive(Debug)]
pub struct SelectedProgramRecovery {
    clock: DemuxClock,
    observer: Option<TransportFaultRecovery>,
    route: Option<DemuxScope>,
    discontinuity: Option<SourceEpochs>,
    limits: ParseLimits,
}

impl SelectedProgramRecovery {
    /// Create an unbound recovery and its PES clock.
    pub fn new(program: u16, limits: ParseLimits) -> Result<Self> {
        Ok(Self {
            clock: DemuxClock::new(program)?,
            observer: None,
            route: None,
            discontinuity: None,
            limits,
        })
    }

    /// Route one source event: the first active PMT binds the observer, the
    /// selected PID's transport packets feed it, and every context the observer
    /// alone cannot take is refused.
    ///
    /// The source cursor and context must describe the event in source order.
    /// The callback verifies a terminal transport diagnostic against its issued
    /// source event before recovery holds the diagnostic.
    // Fetching issued witnesses here costs 8.591% on split PSI headers.
    #[inline]
    pub fn observe(
        &mut self,
        input: &InputCursor,
        event: &TraceEvent,
        context: SourceContext,
        quarantined: bool,
        hold_terminal: impl FnOnce(&mut TransportFaultRecovery) -> Result<()>,
    ) -> Result<()> {
        let unrouted = || PROGRAM_LEVEL_READER_REQUIRED;
        let boundary_error = |error| match error {
            Error::Unsupported(_) => unrouted(),
            error => error,
        };
        if let Some(expected) = self.discontinuity {
            if !matches!(event, TraceEvent::Discontinuity { epochs } if *epochs == expected)
                || input.position() != 0
            {
                return Err(Error::Invalid("source discontinuity not observed"));
            }
            self.discontinuity = None;
            return Ok(());
        }
        if let Some(observer) = self.observer.as_mut() {
            let scope = observer.scope();
            // A spanning PES or PSI event may report its origin in an older
            // entity. The observer binds the current physical input.
            if scope.entity != input.source() || quarantined {
                return Err(unrouted());
            }
            if matches!(event, TraceEvent::Timeline { .. }) {
                return observer
                    .confirm_source_timeline(event, context)
                    .map_err(boundary_error);
            }
            if scope.epochs != context.epochs
                || (observer.awaiting_terminal_completion()
                    && !matches!(event, TraceEvent::Finished))
            {
                return Err(unrouted());
            }
        }
        match event {
            TraceEvent::ProgramMap {
                map, active: true, ..
            } => {
                if self.observer.is_some() || quarantined {
                    return Err(unrouted());
                }
                let observer = TransportFaultRecovery::for_selected_program(
                    input,
                    self.clock.program(),
                    map,
                    context.epochs,
                    self.limits,
                )?;
                let scope = observer.scope();
                if self.route.is_some_and(|old| {
                    (old.pid, old.stream_type, old.stream_id)
                        != (scope.pid, scope.stream_type, scope.stream_id)
                }) {
                    return Err(unrouted());
                }
                self.route = Some(scope);
                self.observer = Some(observer);
            }
            TraceEvent::Transport(packet) => {
                if let Some(observer) = self.observer.as_mut()
                    && packet.pid == observer.scope().pid
                {
                    observer
                        .push(packet.clone(), context)
                        .map_err(|rejected| rejected.error)?;
                }
            }
            TraceEvent::Timeline { .. } | TraceEvent::Discontinuity { .. } => {
                return Err(unrouted());
            }
            TraceEvent::Diagnostic(fault)
                if self
                    .observer
                    .as_ref()
                    .is_some_and(TransportFaultRecovery::awaiting_source_fault) =>
            {
                self.observer
                    .as_mut()
                    .ok_or_else(unrouted)?
                    .confirm_source_fault(fault, context)?;
            }
            TraceEvent::Diagnostic(fault)
                if fault.rejected.is_some()
                    && matches!(fault.error, PCR_ENCODING | OPCR_WITHOUT_PCR) =>
            {
                self.observer
                    .as_mut()
                    .ok_or_else(unrouted)?
                    .push_rejected_fault(fault.clone(), context)
                    .map_err(|rejected| rejected.error)?;
            }
            TraceEvent::Diagnostic(fault) if fault.breaks_packet_grid() => {
                hold_terminal(self.observer.as_mut().ok_or_else(unrouted)?)
                    .map_err(boundary_error)?;
            }
            TraceEvent::Diagnostic(fault)
                if matches!(fault.kind, FaultKind::Transport | FaultKind::Program)
                    || (fault.kind == FaultKind::Pes
                        && matches!(fault.error, TIMESTAMP_MARKERS | FORBIDDEN_TIME_FLAGS))
                    || (fault.kind == FaultKind::Psi && self.observer.is_some()) =>
            {
                return Err(unrouted());
            }
            // Loss, duplicate and truncation diagnostics stay with the source view;
            // the observer sees the real carriers, never the source PES.
            _ => {}
        }
        Ok(())
    }

    /// Begin a new source epoch. The next event must match this discontinuity.
    #[inline]
    pub fn discontinuity(&mut self, epochs: SourceEpochs) {
        self.observer = None;
        self.discontinuity = Some(epochs);
    }

    /// Whether an active program map has bound the observer.
    #[inline]
    pub fn is_bound(&self) -> bool {
        self.observer.is_some()
    }

    /// Classify an issued malformed-input event using this recovery's observer.
    /// `Ok(None)` leaves the event available under a larger work grant.
    #[inline(always)]
    pub fn classify_source_event(
        &mut self,
        event: &mut MalformedSourceEvent<'_>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<MalformedSourceDisposition>> {
        event.observe(self.observer.as_mut(), work, cancel)
    }

    /// Whether a discontinuity can drop the current bound observer.
    #[inline]
    pub fn discard_idle(&self) -> bool {
        self.observer
            .as_ref()
            .is_none_or(TransportFaultRecovery::discard_idle)
    }

    /// Carry the observer across the next physical input of the same media sequence.
    /// A short grant yields false and leaves the witness available.
    #[inline]
    pub fn continue_media_entity(
        &mut self,
        end: &MediaEntityEnd,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        if let Some(observer) = &mut self.observer {
            observer.continue_media_entity(end, input, work, cancel)
        } else {
            end.validate_continuation(input)?;
            Ok(true)
        }
    }

    /// If a terminal carrier is held, record the physical End that followed it.
    #[inline]
    pub fn seal_terminal_end(
        &mut self,
        end: &MediaEntityEnd,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        if let Some(observer) = &mut self.observer
            && observer.awaiting_terminal_completion()
        {
            observer.seal_terminal_end(end, input, work, cancel)
        } else {
            Ok(true)
        }
    }

    /// If a terminal carrier is held, verify the issuing source's Finished event.
    #[inline]
    pub fn confirm_terminal_finished(
        &mut self,
        context: SourceContext,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        witness: impl FnOnce(&InputCursor) -> Result<ObservedTrace<()>>,
    ) -> Result<bool> {
        if let Some(observer) = &mut self.observer
            && observer.awaiting_terminal_completion()
        {
            let finished = witness(input)?;
            observer.confirm_terminal_finished(&finished, context, input, work, cancel)
        } else {
            Ok(true)
        }
    }

    /// The held terminal carrier, once the source's end has confirmed it.
    pub(crate) fn terminal_confirmation(&self) -> Option<&TransportTailConfirmation> {
        self.observer.as_ref()?.terminal_confirmation()
    }

    /// Confirm a completed logical source with no observation, including any
    /// physical discards already verified by the issued-source operation.
    #[inline]
    pub fn confirm_no_packets(
        &mut self,
        completion: &mut MalformedInputCompletion,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<NoPacketsConfirmation>> {
        completion.confirm_no_packets(self.observer.as_mut(), input, work, cancel)
    }

    /// Declare a logical end and allow the bound observer to drain.
    #[inline]
    pub fn end_of_source(&mut self) -> Result<()> {
        self.observer
            .as_mut()
            .ok_or(PROGRAM_LEVEL_READER_REQUIRED)?
            .end_of_source()
    }

    /// Drain a ready packet from the observer, or request more carriers.
    #[inline]
    pub fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<AssemblyStep<RecoveredPes>> {
        self.observer
            .as_mut()
            .map_or(Ok(AssemblyStep::NeedPayload), |observer| {
                observer.poll(work, cancel)
            })
    }

    /// Place verified header timestamps on the program's compatible PES clock.
    #[inline]
    pub fn project_header(
        &mut self,
        pid: u16,
        epochs: SourceEpochs,
        header: Option<&PesHeader>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<DemuxTimeView>> {
        self.clock.project_header(pid, epochs, header, work, cancel)
    }

    /// Place the encoded timestamp of a confirmed fault on the same clock.
    #[inline]
    pub fn project_pes_fault(
        &mut self,
        packet: &PesFaultPacket,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<DiagnosticTimeView>> {
        self.clock.project_pes_fault(packet, work, cancel)
    }
}
