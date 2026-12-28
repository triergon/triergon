//! The demuxer's packets from rejected carriers.
//!
//! [`RecoveryObserver`] extends [`DemuxObserver`] with packets from rejected OPCR
//! carriers or selected AVC diagnostics ([`PesFaultPacket`]).
//! It keeps the original carrier and follows one program through PAT and PMT
//! changes ([`PatSelection`], [`PmtBindingJob`]).
use crate::compat::check_cancel;
use crate::compat::pes::fault::{
    ADDITIONAL_HEADER_FAULT, ADDITIONAL_TIMESTAMP_FAULT, FaultStep, PesFaultKind, PesFaultPacket,
    TransportFaultJob,
};
use crate::compat::pes::observer::{
    DemuxObserver, DemuxPacket, DemuxScope, PrivateAudioCarriage, PrivateAudioDescriptors,
    RegisteredCarriage, SourceContext,
};
use crate::pes::stream_id;
use crate::psi::stream_type;
use crate::stream::{FaultKind, TraceFault};
use crate::transport::{RejectedTransport, TransportPacket};
use crate::{AssemblyStep, ParseLimits, SourceEpochs};
use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, Error, Refused, Result, SourceLocation, WorkBudget};

mod lifecycle;
mod selected;
pub use lifecycle::{PatRoute, PatSelection, PmtBinding, PmtBindingJob};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecoveryMode {
    AcceptedOnly,
    RejectedOpcr,
    SelectedFaults,
}

/// One packet of a [`RecoveryObserver`].
#[derive(Debug)]
pub enum DemuxObservation {
    /// A packet of accepted input, from the wrapped observer.
    Accepted(DemuxPacket),
    /// A packet from a carrier the source view rejected.
    FromRejectedCarrier(PesFaultPacket),
    /// A packet from a selected carrier with a source diagnostic.
    FromSelectedDiagnostic(PesFaultPacket),
}

/// A [`DemuxObserver`] that also emits the finite PES of one rejected or diagnosed carrier
/// at a time, cut from the carrier itself.
#[derive(Debug)]
pub struct RecoveryObserver {
    inner: DemuxObserver,
    pmt_binding: Option<PmtBinding>,
    mode: RecoveryMode,
    pending: Option<TransportFaultJob>,
    pending_timeline: Option<(u64, SourceEpochs)>,
    last: Option<(u64, u64)>,
    fault: Option<Error>,
}
impl RecoveryObserver {
    /// Observe AVC PES, including TS188 carriers rejected solely for an OPCR without a PCR.
    /// Closure, scope and bound checks follow [`DemuxObserver::new_registered`].
    pub fn new_avc(scope: DemuxScope, budget: Budget, limits: ParseLimits) -> Result<Self> {
        let inner = DemuxObserver::new_registered(scope, RegisteredCarriage::Avc, budget, limits)?;
        Ok(Self::with_observer(inner, RecoveryMode::RejectedOpcr))
    }
    /// Observe finite private-audio PES from accepted carriers.
    ///
    /// Fails as [`DemuxObserver::new_private_audio`] does.
    pub fn new_private_audio(
        scope: DemuxScope,
        carriage: PrivateAudioCarriage,
        descriptors: PrivateAudioDescriptors<'_>,
        budget: Budget,
        limits: ParseLimits,
    ) -> Result<Self> {
        let inner = DemuxObserver::new_private_audio(scope, carriage, descriptors, budget, limits)?;
        Ok(Self::with_observer(inner, RecoveryMode::AcceptedOnly))
    }
    /// Observe finite DVB subtitle PES in the selected program. The namespace,
    /// descriptors and stream identifiers must satisfy [`DemuxObserver::new_dvb_subtitles`].
    pub fn new_dvb_subtitles(
        scope: DemuxScope,
        namespace: crate::psi::DescriptorNamespace,
        descriptors: crate::compat::pes::observer::DvbSubtitlesDescriptors<'_>,
        budget: Budget,
        limits: ParseLimits,
    ) -> Result<Self> {
        let inner =
            DemuxObserver::new_dvb_subtitles(scope, namespace, descriptors, budget, limits)?;
        Ok(Self::with_observer(inner, RecoveryMode::AcceptedOnly))
    }

    fn with_observer(inner: DemuxObserver, mode: RecoveryMode) -> Self {
        Self {
            inner,
            mode,
            pmt_binding: None,
            pending: None,
            pending_timeline: None,
            last: None,
            fault: None,
        }
    }

    fn budget(&self) -> &Budget {
        self.inner.recovery_budget()
    }
    /// Whether an input at `offset` comes after the PMT binding and after every earlier input.
    fn is_next(&self, context: SourceContext, offset: u64) -> bool {
        self.pmt_binding.is_none_or(|binding| {
            context.source_event_ordinal > binding.context.source_event_ordinal
        }) && self
            .last
            .is_none_or(|(event, last)| context.source_event_ordinal > event && offset > last)
    }
    /// Refuses an input at `offset` after a failure, while another is pending or out of order.
    fn check_next(&self, context: SourceContext, offset: u64) -> Result<()> {
        if let Some(error) = self.fault {
            return Err(error);
        }
        if self.pending.is_some() || !self.is_next(context, offset) {
            return Err(Error::Invalid(
                "PES recovery input is pending or out of order",
            ));
        }
        Ok(())
    }
    /// Holds `job`, whose carrier starts at `offset`, until [`Self::poll`] has cut its packet.
    fn hold(&mut self, job: TransportFaultJob, context: SourceContext, offset: u64) {
        self.last = Some((context.source_event_ordinal, offset));
        self.pending = Some(job);
    }

    /// Binds the observer to the input positions `context` found; see
    /// [`DemuxObserver::bind_input`].
    ///
    /// Fails with `Invalid` after input was pushed, and as [`DemuxObserver::bind_input`] does.
    pub fn bind_input(
        &mut self,
        context: &crate::compat::input::InputContext,
        input: &triergon_core::InputCursor,
    ) -> Result<()> {
        if self.pending.is_some() || self.last.is_some() {
            return Err(Error::Invalid(
                "PES recovery startup context must be bound before input",
            ));
        }
        self.inner.bind_input(context, input)
    }
    /// The selected program and PID of the wrapped observer.
    pub fn scope(&self) -> DemuxScope {
        self.inner.scope()
    }
    /// The rejected carrier held for assembly, if any.
    pub fn pending_rejection(&self) -> Option<&RejectedTransport> {
        self.pending.as_ref().and_then(TransportFaultJob::rejection)
    }
    /// Pushes the next accepted carrier of the selected PID in source order.
    ///
    /// Refuses the carrier intact while a pushed input is not drained, out of source order, before
    /// a pending PMT binding resolves, once the observer has failed, or when it is bound to an
    /// input.
    #[expect(
        clippy::result_large_err,
        reason = "recover original charged carrier without allocating a Box"
    )]
    pub fn push_accepted(
        &mut self,
        packet: TransportPacket,
        context: SourceContext,
    ) -> std::result::Result<(), Refused<TransportPacket>> {
        self.push_accepted_bound(packet, context, None)
    }
    /// Admit an accepted carrier against the bound source cursor. A mismatch in
    /// entity, request or byte pool returns the original carrier intact. Other
    /// admission rules follow [`Self::push_accepted`].
    #[expect(
        clippy::result_large_err,
        reason = "recover original charged inline carrier"
    )]
    pub fn push_accepted_with_input(
        &mut self,
        packet: TransportPacket,
        context: SourceContext,
        input: &triergon_core::InputCursor,
    ) -> std::result::Result<(), Refused<TransportPacket>> {
        self.push_accepted_bound(packet, context, Some(input))
    }
    #[expect(
        clippy::result_large_err,
        reason = "recover original charged inline carrier"
    )]
    fn push_accepted_bound(
        &mut self,
        packet: TransportPacket,
        context: SourceContext,
        input: Option<&triergon_core::InputCursor>,
    ) -> std::result::Result<(), Refused<TransportPacket>> {
        let offset = packet.source_offset;
        let admission = self.inner.validate_input(input);
        if let Err(error) = admission.and_then(|()| self.check_next(context, offset)) {
            return Err(Refused {
                error,
                value: packet,
            });
        }
        if self.mode == RecoveryMode::SelectedFaults && selected::has_selected_hint(&packet) {
            let job = TransportFaultJob::new(packet, context, &self.inner, input)?;
            self.hold(job, context, offset);
            return Ok(());
        }
        let boundary = self.mode == RecoveryMode::SelectedFaults
            && packet.discontinuity_indicator()
            && packet.adaptation.as_ref().is_some_and(|a| a.pcr.is_some());
        if boundary {
            if !self.inner.recovery_idle() || packet.prefix.is_some() || !packet.payload_unit_start
            {
                return Err(Refused {
                    error: Error::Unsupported(
                        "selected PCR boundary must be drained finite TS188 PUSI",
                    ),
                    value: packet,
                });
            }
            self.inner.push_clock_boundary(packet, context, input)?;
            self.pending_timeline = Some((context.source_event_ordinal, context.epochs));
        } else {
            self.inner.push_unconfirmed(packet, context, input)?;
        }
        self.last = Some((context.source_event_ordinal, offset));
        Ok(())
    }
    /// Pushes a carrier the source view rejected, to assemble its packet under the policy.
    ///
    /// Refuses the rejection intact with `Unsupported` outside the policy's carrier shape, with
    /// `Invalid` while input is not drained or out of source order, and with `ForeignPool` for
    /// another byte pool.
    #[expect(
        clippy::result_large_err,
        reason = "recover original charged rejection, error and full storage inline"
    )]
    pub fn push_rejected(
        &mut self,
        rejection: RejectedTransport,
        context: SourceContext,
    ) -> std::result::Result<(), Refused<RejectedTransport>> {
        let offset = rejection.source_offset();
        let admission = self.check_next(context, offset).and_then(|()| {
            if self.mode == RecoveryMode::AcceptedOnly {
                return Err(Error::Unsupported(if self.inner.is_dvb_subtitles() {
                    "DVB subtitle PES does not recover rejected carriers"
                } else {
                    "private audio PES does not recover rejected carriers"
                }));
            }
            if rejection.error() != PesFaultKind::OpcrWithoutPcr.source_error() {
                return Err(Error::Unsupported(
                    "PES recovery requires a carrier rejected only for OPCR without PCR",
                ));
            }
            let fault = TraceFault {
                kind: FaultKind::Transport,
                pid: None,
                location: SourceLocation {
                    source: self.scope().entity,
                    offset,
                },
                error: rejection.error(),
                rejected: Some(rejection.clone()),
            };
            TransportFaultJob::new_rejected(fault, context, &self.inner)
                .map_err(|refused| refused.error)
        });
        match admission {
            Ok(job) => {
                self.hold(job, context, offset);
                Ok(())
            }
            Err(error) => Err(Refused {
                error,
                value: rejection,
            }),
        }
    }
    /// Declares logical end of the source.
    ///
    /// Fails with `Invalid` while a pushed input is not drained, and as
    /// [`DemuxObserver::end_of_source`] does.
    pub fn end_of_source(&mut self) -> Result<()> {
        if self.pending.is_some() {
            return Err(Error::Invalid(
                "rejected-carrier recovery must drain pending input",
            ));
        }
        self.inner.end_of_source()
    }
    /// Advances within `work` and returns the next packet; see [`DemuxObserver::poll`] for the
    /// steps and errors.
    pub fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<AssemblyStep<DemuxObservation>> {
        self.poll_bound(work, cancel, None)
    }
    /// Poll recovery for the bound input, with the work and outcomes of [`Self::poll`].
    /// A cursor identity or pool mismatch is refused before assembly advances.
    pub fn poll_with_input(
        &mut self,
        input: &triergon_core::InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<AssemblyStep<DemuxObservation>> {
        self.poll_bound(work, cancel, Some(input))
    }
    fn poll_bound(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        input: Option<&triergon_core::InputCursor>,
    ) -> Result<AssemblyStep<DemuxObservation>> {
        self.inner.validate_input(input)?;
        if let Some(error) = self.fault {
            return Err(error);
        }
        let result = self.poll_inner(work, cancel, input);
        if let Err(error) = &result
            && !crate::retryable(*error)
        {
            self.fault = Some(*error);
        }
        result
    }
    /// Polls the pending transport fault `job`, which stays pending until it has output.
    fn poll_transport_fault(
        &mut self,
        mut job: TransportFaultJob,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<AssemblyStep<DemuxObservation>> {
        let opcr = job.kind() == PesFaultKind::OpcrWithoutPcr;
        let step = match job.poll(&self.inner, work, cancel) {
            Ok(FaultStep::Output(publication)) => {
                let packet = job.finish(publication, &mut self.inner);
                return Ok(AssemblyStep::Output(if opcr {
                    DemuxObservation::FromRejectedCarrier(packet)
                } else {
                    DemuxObservation::FromSelectedDiagnostic(packet)
                }));
            }
            Ok(FaultStep::Yield) => Ok(AssemblyStep::Yield),
            Ok(FaultStep::NeedDiagnostic) => Ok(AssemblyStep::NeedPayload),
            Err(ADDITIONAL_HEADER_FAULT) if opcr => Err(Error::Unsupported(
                "rejected PES requires an MPEG-2 PTS-only header with no extra flags",
            )),
            Err(ADDITIONAL_TIMESTAMP_FAULT) if opcr => Err(Error::Invalid(
                "invalid PTS prefix or marker bits in rejected PES",
            )),
            Err(error) => Err(error),
        };
        self.pending = Some(job);
        step
    }

    fn poll_inner(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        input: Option<&triergon_core::InputCursor>,
    ) -> Result<AssemblyStep<DemuxObservation>> {
        match self.pending.take() {
            None => self
                .inner
                .poll_payload_bound(work, cancel, input)
                .map(|step| step.map(DemuxObservation::Accepted)),
            Some(job) => self.poll_transport_fault(job, work, cancel),
        }
    }
}
