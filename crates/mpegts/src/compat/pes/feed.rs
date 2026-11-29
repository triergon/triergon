//! Payload ownership and packet admission for a transport PES feed.

use super::observer::{
    CompactDemuxPacket, CompactPayload, DemuxPacket, DemuxPayloadKind, DemuxSpan, PES_CORRUPT,
    PrivateAudioCarriage, RegisteredCarriage,
};
use super::{FeedObserver, ReadyContinuation, SourceContext};
use crate::pes::PesHeader;
use crate::stream::feed::{PAYLOAD_RUN_WORK, matches_payload_header};
use crate::stream::{FeedCarrier, FeedPayloadRun};
use crate::transport::carrier::{PLAIN_PAYLOAD_BYTES, TS188_BYTES};
use crate::transport::framer::FramedCarrier;
use crate::{SourceEpochs, SourceRange};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{Budget, BudgetVec, Error, Result, SourceLocation, WorkBudget};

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

impl PesInput for DemuxPacket {
    fn facts(&self) -> PesFacts<'_> {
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
            empty: self.spans.is_empty(),
            payload_budget: self.spans.budget(),
            header_budget: self.header_source_ranges.budget(),
        }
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
            empty: self.spans.is_empty(),
            payload_budget: self.spans.budget(),
            header_budget: self.header_source_ranges.budget(),
        }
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
