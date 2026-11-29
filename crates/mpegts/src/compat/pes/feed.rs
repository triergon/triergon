//! Payload ownership and packet admission for a transport PES feed.

use super::observer::{
    CompactDemuxPacket, CompactPayload, DemuxPacket, DemuxPayloadKind, DemuxSpan, PES_CORRUPT,
    PrivateAudioCarriage, RegisteredCarriage,
};
use super::{FeedObserver, ReadyContinuation, SourceContext};
use crate::pes::PesHeader;
use crate::psi::DescriptorNamespace;
use crate::stream::feed::{PAYLOAD_RUN_WORK, matches_payload_header};
use crate::stream::{
    FeedCarrier, FeedContinuation, FeedItem, FeedPayloadRun, TraceEvent, TransportStream,
};
use crate::transport::TransportPacket;
use crate::transport::carrier::{PLAIN_PAYLOAD_BYTES, TS188_BYTES};
use crate::transport::framer::FramedCarrier;
use crate::{ParseLimits, SourceEpochs, SourceRange};
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{
    Budget, BudgetVec, Error, InputCursor, Result, SourceLocation, Step, WorkBudget,
};

/// A TS188 source that validates PES and offers continuation carriers to a
/// compatible PES observer. Published events retain their source order.
#[derive(Debug)]
#[repr(transparent)]
pub struct TransportFeed(TransportStream);

impl Deref for TransportFeed {
    type Target = TransportStream;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl TransportFeed {
    /// Read one independent segment, sharing complete carriers with the
    /// input window and validating source PES without retaining it. Feed
    /// callers still receive transport packets, program tables and faults. Limits and
    /// program selection follow [`TransportStream::new_single_program_segment`].
    pub fn segment(
        budget: Budget,
        limits: ParseLimits,
        descriptor_namespace: DescriptorNamespace,
    ) -> Result<Self> {
        TransportStream::new_feed::<false>(budget, limits, descriptor_namespace).map(Self)
    }

    /// Read a sequential TS188 input for a progressive feed: continuation carriers of a PES
    /// are offered to the feed once their continuity is checked
    /// ([`Self::poll_feed_with_payload_runs`]); PAT, PMT, continuity breaks, clock transitions and
    /// faults are published as events. Limits and program selection follow
    /// [`TransportStream::new_single_program_segment`].
    pub fn progressive(
        budget: Budget,
        limits: ParseLimits,
        descriptor_namespace: DescriptorNamespace,
    ) -> Result<Self> {
        TransportStream::new_feed::<true>(budget, limits, descriptor_namespace).map(Self)
    }

    /// Advances to the next published source event without accepting continuations.
    /// The parser still counts suppressed source events.
    pub fn poll(
        &mut self,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<TraceEvent>> {
        self.poll_feed(input, work, cancel, &mut |_, _, _, _| {
            Ok(FeedContinuation::Emit)
        })
    }

    /// Number of source events suppressed since the last call.
    pub fn take_feed_omissions(&mut self) -> u64 {
        self.0.take_feed_omissions()
    }

    /// Begin a new source epoch after all pending work has drained.
    /// Fails if a carrier or section is still being processed.
    pub fn discontinuity(&mut self) -> Result<()> {
        self.0.discontinuity()
    }

    /// Declare logical EOF once the last physical input entity has drained.
    pub fn end_of_source(&mut self) -> Result<()> {
        self.0.end_of_source()
    }

    /// Offer stable PES continuations to a feed before publishing a trace event.
    /// The callback receives the number of preceding events omitted in this poll
    /// window and the current source epochs. Buffered consumes the carrier,
    /// and Yield consumes it and returns control to the feed. Both advance
    /// the omitted count. Emit and errors must leave the carrier unchanged.
    /// After an error, the carrier is retained for ordinary transport delivery.
    pub fn poll_feed(
        &mut self,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        consume: &mut impl FnMut(
            &mut TransportPacket,
            u64,
            SourceEpochs,
            &mut WorkBudget,
        ) -> Result<FeedContinuation>,
    ) -> Result<Step<TraceEvent>> {
        poll_literal_packets(&mut self.0, input, work, cancel, consume)
    }

    /// Compare the literal source's single-carrier feed projection without accepting runs.
    #[cfg(feature = "reference-trace")]
    pub fn poll_literal_source(
        stream: &mut TransportStream,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        consume: &mut impl FnMut(
            &mut TransportPacket,
            u64,
            SourceEpochs,
            &mut WorkBudget,
        ) -> Result<FeedContinuation>,
    ) -> Result<Step<TraceEvent>> {
        poll_literal_packets(stream, input, work, cancel, consume)
    }

    /// Offer single continuations in carrier form when comparing source event views.
    /// Complete or refused input retains its ordinary transport events.
    #[cfg(any(test, feature = "reference-trace"))]
    pub fn poll_source_with_carriers(
        stream: &mut TransportStream,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        consume: &mut impl FnMut(
            FeedCarrier<'_>,
            u64,
            SourceEpochs,
            &mut WorkBudget,
        ) -> Result<FeedContinuation>,
    ) -> Result<Step<TraceEvent>> {
        // These modes offer no payload runs; a declined run would fall back to its carriers.
        let mut single = |item: FeedItem<'_>, omitted, epochs, work: &mut WorkBudget| {
            let FeedItem::Carrier(carrier) = item else {
                return Ok(FeedContinuation::Emit);
            };
            consume(carrier, omitted, epochs, work)
        };
        if stream.provides_feed_runs() {
            stream.poll_feed_inner::<true, false>(input, work, cancel, &mut single)
        } else {
            stream.poll_feed_inner::<false, false>(input, work, cancel, &mut single)
        }
    }

    /// Offer compact carriers and shared-window runs of complete TS188 carriers
    /// on progressive feeds. Accept a run with
    /// [`FeedPayloadRun::append_ready`]. The
    /// callback’s [`FeedContinuation`] applies to ordinary carriers. Invalid input and
    /// cancellation use the same errors as the ordinary feed, and callback errors propagate.
    pub fn poll_feed_with_payload_runs(
        &mut self,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        consume: &mut impl FnMut(
            FeedItem<'_>,
            u64,
            SourceEpochs,
            &mut WorkBudget,
        ) -> Result<FeedContinuation>,
    ) -> Result<Step<TraceEvent>> {
        if self.0.provides_feed_runs() {
            self.0
                .poll_feed_inner::<true, true>(input, work, cancel, consume)
        } else {
            self.0
                .poll_feed_inner::<false, false>(input, work, cancel, consume)
        }
    }
}

fn poll_literal_packets(
    stream: &mut TransportStream,
    input: &mut InputCursor,
    work: &mut WorkBudget,
    cancel: &AtomicBool,
    consume: &mut impl FnMut(
        &mut TransportPacket,
        u64,
        SourceEpochs,
        &mut WorkBudget,
    ) -> Result<FeedContinuation>,
) -> Result<Step<TraceEvent>> {
    // This mode offers literal carriers only; anything else would be emitted as it is.
    stream.poll_feed_inner::<false, false>(input, work, cancel, |item, omitted, epochs, work| {
        let FeedItem::Carrier(FeedCarrier(FramedCarrier::Packet(packet))) = item else {
            return Ok(FeedContinuation::Emit);
        };
        consume(packet, omitted, epochs, work)
    })
}

/// What a reader checks of a PES before it takes the payload, the same for
/// owned and compact payloads.
#[derive(Debug)]
pub struct PesFacts<'a> {
    /// The program number of the PMT that declared the stream.
    pub program: u16,
    /// The PID the PES was carried on.
    pub pid: u16,
    /// Where the PES started in the source.
    pub source_origin: SourceLocation,
    /// The source's clock and configuration epochs at the PES.
    pub source_epochs: SourceEpochs,
    /// Demux packet flags.
    pub flags: u32,
    /// The PES header's `stream_id` byte, such as 0xe0 for video.
    pub stream_id: u8,
    /// How the payload is carried.
    pub payload_kind: DemuxPayloadKind,
    /// The PES header as the source carries it.
    pub source_header: &'a PesHeader,
    time_header_applies: bool,
    /// Payload length in bytes.
    pub payload_len: usize,
    /// Whether the payload is empty.
    pub empty: bool,
    /// The pool the payload's storage is charged to.
    pub payload_budget: &'a Budget,
    /// The pool the header range list is charged to.
    pub header_budget: &'a Budget,
}

impl PesFacts<'_> {
    /// Whether the demuxer marks the payload damaged or incomplete.
    #[inline]
    pub const fn is_corrupt(&self) -> bool {
        self.flags & PES_CORRUPT != 0
    }

    /// The header whose timestamps apply, if any.
    pub fn time_header(&self) -> Option<&PesHeader> {
        self.time_header_applies.then_some(self.source_header)
    }
}

/// A completed PES as a reader takes it: owned spans or a compact payload.
pub trait PesInput {
    /// What the reader checks before taking the payload.
    fn facts(&self) -> PesFacts<'_>;
    /// The payload, and the header source ranges a reader does not read.
    fn into_parts(self) -> (CompactPayload, BudgetVec<SourceRange>);
}

/// The lists of the PES a reader consumed last, kept until the reader's owner
/// hands them back to the observer that emitted them.
#[derive(Debug, Default)]
pub struct SpentLists {
    /// The payload span list.
    pub spans: Option<BudgetVec<DemuxSpan>>,
    /// The header source range list.
    pub header: Option<BudgetVec<SourceRange>>,
}

impl<P> DemuxPacket<P> {
    fn feed_facts<'a>(&'a self, empty: bool, payload_budget: &'a Budget) -> PesFacts<'a> {
        PesFacts {
            program: self.program,
            pid: self.pid,
            source_origin: self.source_origin,
            source_epochs: self.source_epochs,
            flags: self.flags,
            stream_id: self.stream_id,
            payload_kind: self.payload_kind,
            source_header: &self.source_header,
            time_header_applies: self.time_header_applies,
            payload_len: self.payload_len,
            empty,
            payload_budget,
            header_budget: self.header_source_ranges.budget(),
        }
    }
}

impl PesInput for DemuxPacket {
    fn facts(&self) -> PesFacts<'_> {
        self.feed_facts(self.spans.is_empty(), self.spans.budget())
    }
    fn into_parts(self) -> (CompactPayload, BudgetVec<SourceRange>) {
        (
            CompactPayload::from_spans(self.spans),
            self.header_source_ranges,
        )
    }
}

impl PesInput for CompactDemuxPacket {
    fn facts(&self) -> PesFacts<'_> {
        self.feed_facts(self.spans.is_empty(), self.spans.budget())
    }
    fn into_parts(self) -> (CompactPayload, BudgetVec<SourceRange>) {
        (self.spans, self.header_source_ranges)
    }
}

/// A completed PES of a feed, with its payload as the observer delivers it.
#[derive(Debug)]
pub enum FeedPacket {
    /// Payload spans of the shared input windows.
    Owned(DemuxPacket),
    /// One compact payload per carrier run.
    Compact(CompactDemuxPacket),
}

/// Explicit packet interpretation for one selected PID of a TS program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Carriage {
    /// A registered stream type, such as AVC, HEVC or ADTS AAC.
    Registered(RegisteredCarriage),
    /// AC-3, E-AC-3 or DVB audio in private-stream PES.
    PrivateAudio(PrivateAudioCarriage),
    /// DVB subtitles.
    DvbSubtitles,
    /// Resolve the established AAC and private-audio profiles from each active PMT.
    AudioFromPmt,
}

impl FeedCarrier<'_> {
    /// Transfer the payload when the observer can append it without allocation.
    /// An unhandled carrier remains available for ordinary delivery.
    pub fn append_ready_continuation<P>(
        self,
        observer: &mut FeedObserver<P>,
        context: SourceContext,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ReadyContinuation> {
        match self.0 {
            FramedCarrier::Packet(packet) => {
                observer.append_ready_continuation(packet, context, work, cancel)
            }
            FramedCarrier::Plain(packet) => observer
                .state
                .append_plain_continuation(packet, context, work, cancel),
        }
    }
}

impl FeedPayloadRun<'_> {
    /// Accept a run of at least two carriers, up to the caller's event limit.
    /// False leaves input, work, observer and source state ready for the
    /// ordinary carrier path.
    pub fn append_ready<P>(
        self,
        observer: &mut FeedObserver<P>,
        context: SourceContext,
        maximum: usize,
        work: &mut WorkBudget,
    ) -> Result<bool> {
        if context.epochs != self.epochs || context.byte_run_epoch.is_some() {
            return Ok(false);
        }
        let Some(carrier) = self.input.buffered_owner() else {
            return Ok(false);
        };
        let start = SourceLocation {
            source: self.input.source(),
            offset: self.input.position(),
        };
        let (slots, growth) =
            observer
                .state
                .payload_run_capacity(carrier, self.pid, self.counter, start, context);
        let growth_work = growth.as_ref().map_or(0, |plan| plan.remaining);
        let work_limit = work
            .remaining()
            .saturating_sub(1)
            .saturating_sub(growth_work)
            / PAYLOAD_RUN_WORK;
        let maximum = maximum
            .min(self.maximum)
            .min(usize::try_from(work_limit).unwrap_or(usize::MAX))
            .min(slots);
        if maximum < 2 {
            return Ok(false);
        }

        // The first two headers were checked before routing the run. Finish
        // the probe inside this window, stopping before the first exception.
        let mut carriers = 2;
        for ts in self
            .input
            .buffered()
            .chunks_exact(TS188_BYTES)
            .take(maximum)
            .skip(2)
        {
            if self.cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let expected = self.counter.wrapping_add(carriers as u8) & 15;
            if !matches_payload_header(ts, self.pid, expected) {
                break;
            }
            carriers += 1;
        }
        let events = 2 * carriers as u64;
        let Some(omissions) = self.omissions.checked_add(events) else {
            return Ok(false);
        };
        if context.source_event_ordinal.checked_add(events).is_none() {
            return Ok(false);
        }
        if self.cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let replacement = if let Some(growth) = growth {
            let Some(replacement) = observer.state.prepare_payload_run_growth(&growth) else {
                return Ok(false);
            };
            Some(replacement)
        } else {
            None
        };

        // The cursor charges the input bytes. The remaining checks and span
        // writes have already been bounded and need no allocation.
        let bytes = self
            .framer
            .read_payload_run(self.input, carriers, work, self.cancel)?;
        let charged = work
            .try_charge(growth_work + (PAYLOAD_RUN_WORK - TS188_BYTES as u64) * carriers as u64);
        debug_assert!(charged);
        observer.state.append_payload_run(
            bytes,
            start,
            context,
            self.counter,
            replacement,
            |last| {
                self.continuity.record_payload_run(self.counter, last);
            },
        )?;
        self.assembler
            .record_body_carriers(carriers, carriers * PLAIN_PAYLOAD_BYTES);
        *self.omissions = omissions;
        Ok(true)
    }
}
