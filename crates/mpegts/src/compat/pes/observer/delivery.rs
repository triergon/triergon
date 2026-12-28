//! Output modes over the same selected PES assembly.

use super::{
    CompactDemuxPacket, DemuxObserver, DemuxScope, DemuxSpan, ReadyContinuation, SourceContext,
    selected_track_kind,
};
use crate::compat::input::InputContext;
use crate::compat::pes::FeedPacket;
use crate::psi::ElementaryStream;
use crate::stream::MediaEntityEnd;
use crate::transport::TransportPacket;
use crate::{AssemblyStep, SourceRange};
use std::marker::PhantomData;
use std::sync::atomic::AtomicBool;
use triergon_core::{BudgetVec, InputCursor, Refused, Result, WorkBudget, container::MediaKind};

// The payload mode is a type only here: `DemuxObserver` itself measured slower when generic.
/// Observes one selected stream with a payload mode chosen at admission. Each
/// delivered [`FeedPacket`] carries the chosen representation.
#[repr(transparent)]
#[derive(Debug)]
pub struct FeedObserver<P = FeedPacket> {
    pub(crate) state: DemuxObserver,
    output: PhantomData<fn() -> P>,
}

/// Observes one registered stream with compact carrier runs.
pub type CompactDemuxObserver = FeedObserver<CompactDemuxPacket>;

impl DemuxObserver {
    /// Use this observer in a feed that accepts either packet representation.
    pub fn into_feed(self) -> FeedObserver {
        FeedObserver::from_state(self)
    }

    /// Deliver compact payloads from a fresh registered observer. After input,
    /// or for private PES, the refusal retains the original observer.
    #[expect(
        clippy::result_large_err,
        reason = "return the original charged observer"
    )]
    pub fn into_compact(mut self) -> std::result::Result<CompactDemuxObserver, Refused<Self>> {
        match self.select_compact_payloads() {
            Ok(()) => Ok(FeedObserver::from_state(self)),
            Err(error) => Err(Refused { error, value: self }),
        }
    }
}

impl<P> FeedObserver<P> {
    fn from_state(state: DemuxObserver) -> Self {
        Self {
            state,
            output: PhantomData,
        }
    }

    /// The selected program, PID, input and epochs.
    pub fn scope(&self) -> DemuxScope {
        self.state.scope()
    }

    /// The selected kind for this entry in the active program map.
    pub fn track_kind(&self, stream: &ElementaryStream) -> MediaKind {
        selected_track_kind(stream, Some(&self.state))
    }

    /// Apply the same source and request binding as an owned observer.
    pub fn bind_input(&mut self, context: &InputContext, input: &InputCursor) -> Result<()> {
        self.state.bind_input(context, input)
    }

    /// Admit the next carrier, returning it intact on refusal.
    #[expect(
        clippy::result_large_err,
        reason = "return the original charged carrier"
    )]
    #[inline(always)]
    pub fn push(
        &mut self,
        packet: TransportPacket,
        context: SourceContext,
    ) -> std::result::Result<(), Refused<TransportPacket>> {
        self.state.push(packet, context)
    }

    /// Admit the next carrier from the bound source cursor.
    #[expect(
        clippy::result_large_err,
        reason = "return the original charged carrier"
    )]
    #[inline(always)]
    pub fn push_with_input(
        &mut self,
        packet: TransportPacket,
        context: SourceContext,
        input: &InputCursor,
    ) -> std::result::Result<(), Refused<TransportPacket>> {
        self.state.push_with_input(packet, context, input)
    }

    /// Keep the charged payload while the caller retains the original transport event.
    #[inline(always)]
    pub fn push_borrowed(
        &mut self,
        packet: &TransportPacket,
        context: SourceContext,
        input: Option<&InputCursor>,
    ) -> Result<()> {
        self.state.push_borrowed(packet, context, input)
    }

    /// Append an eligible TS188 continuation without allocation.
    #[inline(always)]
    pub fn append_ready_continuation(
        &mut self,
        packet: &mut TransportPacket,
        context: SourceContext,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ReadyContinuation> {
        self.state
            .append_ready_continuation(packet, context, work, cancel)
    }

    /// Append an eligible continuation while retaining the original transport event.
    #[inline(always)]
    pub fn append_ready_borrowed_continuation(
        &mut self,
        packet: &TransportPacket,
        context: SourceContext,
        input: &InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ReadyContinuation> {
        self.state
            .append_ready_borrowed_continuation(packet, context, input, work, cancel)
    }

    /// Continue the same logical PES operation at a witnessed physical input boundary.
    pub fn continue_media_entity(
        &mut self,
        end: &MediaEntityEnd,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        self.state.continue_media_entity(end, input, work, cancel)
    }

    /// Declare logical EOF after all admitted carriers and outputs have drained.
    pub fn end_of_source(&mut self) -> Result<()> {
        self.state.end_of_source()
    }

    /// Hand back the charged payload table once its bytes have been consumed.
    pub fn reuse_payload_spans(&mut self, spans: BudgetVec<DemuxSpan>) {
        self.state.reuse_payload_spans(spans);
    }

    /// Hand back the charged source-range table after consuming a packet.
    pub fn reuse_header_ranges(&mut self, ranges: BudgetVec<SourceRange>) {
        self.state.reuse_header_ranges(ranges);
    }
}

impl CompactDemuxObserver {
    /// Use this observer in a feed that accepts either packet representation.
    pub fn into_feed(self) -> FeedObserver {
        FeedObserver::from_state(self.state)
    }

    /// Advance the compact observer with the supplied work and cancellation.
    /// A bound observer requires its source cursor.
    #[inline(always)]
    pub fn poll(
        &mut self,
        input: Option<&InputCursor>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<AssemblyStep<CompactDemuxPacket>> {
        self.state.poll_payload_bound(work, cancel, input)
    }
}

impl FeedObserver {
    /// Advance the observer using the output representation chosen at admission.
    /// A bound observer requires its source cursor.
    #[inline(always)]
    pub fn poll(
        &mut self,
        input: Option<&InputCursor>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<AssemblyStep<FeedPacket>> {
        if self.state.groups_payload_runs() {
            self.state
                .poll_payload_bound(work, cancel, input)
                .map(|step| step.map(FeedPacket::Compact))
        } else {
            self.state
                .poll_payload_bound(work, cancel, input)
                .map(|step| step.map(FeedPacket::Owned))
        }
    }
}
