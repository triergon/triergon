//! H.222.0 2.4.3.6-8: bounded PES assembly with original timestamp/header facts.
//! This module deliberately does not group codec access units or infer DTS.
mod assembler;
mod header;
pub mod stream_id;

pub use assembler::PesAssembler;
pub(crate) use assembler::{FINITE_SURPLUS, UNBOUNDED_NON_VIDEO};
pub(crate) use header::{
    FORBIDDEN_TIME_FLAGS, HeaderBuffer, HeaderProgress, HeaderStage, HeaderTarget, PacketPrefix,
    START_CODE, START_CODE_PREFIX, TIMESTAMP_MARKERS, append_header,
};
pub(crate) use header::{
    declared_total, parse_header, parse_timed_header, timestamp_bits, timestamp_markers,
};

use crate::{SourceEpochs, SourceRange};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{BudgetVec, Bytes, Error, Result, Time, WorkBudget};

pub(crate) const HEADER_MAX: usize = 264; // 9 fixed bytes plus 8-bit optional-header length
const INLINE_HEADER_BYTES: usize = 19; // Fixed header plus PTS and DTS.

/// The part of a carrier inside the declared PES extent and its end conditions.
pub(crate) struct BodyCut {
    pub(crate) bytes: usize,
    pub(crate) surplus: bool,
    pub(crate) complete: bool,
}

impl BodyCut {
    #[inline(always)]
    pub(crate) fn new(available: usize, remaining: Option<usize>) -> Self {
        let bytes = remaining.map_or(available, |limit| limit.min(available));
        Self {
            bytes,
            surplus: bytes < available,
            complete: remaining == Some(bytes),
        }
    }
}

#[derive(Clone, Debug)]
enum HeaderBytes {
    Inline {
        data: [u8; INLINE_HEADER_BYTES],
        length: u8,
    },
    Extended(Bytes),
}

impl HeaderBytes {
    /// `bytes` held inline; `None` when they are longer than `INLINE_HEADER_BYTES`.
    fn inline(bytes: &[u8]) -> Option<Self> {
        let mut data = [0; INLINE_HEADER_BYTES];
        data.get_mut(..bytes.len())?.copy_from_slice(bytes);
        Some(Self::Inline {
            data,
            length: bytes.len() as u8,
        })
    }
}

/// The parsed fixed and optional header of one PES packet, with its original bytes.
#[derive(Clone, Debug)]
pub struct PesHeader {
    /// The 8-bit stream ID after the start code prefix.
    pub stream_id: u8,
    /// Wire byte count following the 6-byte prefix and length field. Zero marks an unbounded PES.
    pub declared_packet_length: u16,
    /// The raw 33-bit PTS in 90 kHz ticks, when the header carries one.
    pub pts_raw33: Option<u64>,
    /// The raw 33-bit DTS in 90 kHz ticks, when the header carries one. Never inferred from the
    /// PTS.
    pub dts_raw33: Option<u64>,
    /// Whether the header signals that a data unit starts at the beginning of the payload.
    pub data_alignment_indicator: bool,
    /// Whether the wire header marks this PES as higher priority.
    pub priority: bool,
    raw: HeaderBytes,
}
impl PesHeader {
    /// The original header bytes, from the start code prefix through the optional header fields and
    /// stuffing.
    pub fn as_bytes(&self) -> &[u8] {
        match &self.raw {
            HeaderBytes::Inline { data, length } => &data[..usize::from(*length)],
            HeaderBytes::Extended(bytes) => bytes.as_ref(),
        }
    }

    pub(crate) fn retained_storage(&self) -> usize {
        match &self.raw {
            HeaderBytes::Inline { .. } => 0,
            HeaderBytes::Extended(bytes) => bytes.retained_storage_bytes(),
        }
    }
    /// Raw PTS as exact 90 kHz time in period zero, if the header carries one.
    pub fn raw_pts_time(&self) -> Option<Time> {
        self.pts_raw33
            .map(i128::from)
            .map(crate::clock::raw_time::<90_000>)
    }
    /// Raw DTS as exact 90 kHz time in period zero, if the header carries one.
    pub fn raw_dts_time(&self) -> Option<Time> {
        self.dts_raw33
            .map(i128::from)
            .map(crate::clock::raw_time::<90_000>)
    }
}

/// One contiguous run of PES payload bytes from a single transport packet payload.
#[derive(Debug)]
pub struct PesSpan {
    bytes: Bytes,
    start: usize,
    source: SourceRange,
}
impl AsRef<[u8]> for PesSpan {
    fn as_ref(&self) -> &[u8] {
        &self.bytes.as_ref()[self.start..self.start + self.source.bytes]
    }
}
impl PesSpan {
    /// Alias exactly this elementary byte range in the original charged carrier payload.
    /// Validated spans are in bounds, so aliasing one normally succeeds without copying.
    pub fn payload_bytes(&self) -> Result<Bytes> {
        self.bytes.slice(self.start..self.start + self.source.bytes)
    }

    /// Physical source entity, starting byte offset and byte count of the span.
    pub fn source_range(&self) -> SourceRange {
        self.source
    }
    /// The transport payload bytes this span aliases; the span is a subrange of them.
    pub fn backing_bytes(&self) -> &Bytes {
        &self.bytes
    }
}

/// A cooperative scan of the unique charged backings retained by a PES.
#[derive(Debug)]
pub(crate) struct BackingAudit {
    minimum: usize,
    span: usize,
    prior: usize,
}

impl BackingAudit {
    pub(crate) fn new(minimum: usize) -> Self {
        Self {
            minimum,
            span: 0,
            prior: 0,
        }
    }

    pub(crate) fn minimum(&self) -> usize {
        self.minimum
    }

    pub(crate) fn covers_pending(&self, admitted_spans: usize) -> bool {
        self.span > admitted_spans
    }

    pub(crate) fn step(
        &mut self,
        spans: &[PesSpan],
        pending: Option<&Bytes>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        // Count the pending payload after all admitted spans.
        while let Some(bytes) = spans.get(self.span).map_or_else(
            || {
                if self.span == spans.len() {
                    pending
                } else {
                    None
                }
            },
            |span| Some(span.backing_bytes()),
        ) {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if !work.try_charge(1) {
                return Ok(false);
            }
            if self.prior == self.span {
                self.minimum = self
                    .minimum
                    .checked_add(bytes.retained_storage_bytes())
                    .ok_or(Error::Overflow)?;
            } else if !bytes.shares_storage_with(spans[self.prior].backing_bytes()) {
                self.prior += 1;
                continue;
            }
            self.span += 1;
            self.prior = 0;
        }
        Ok(true)
    }
}

/// One assembled PES packet: header, source facts and payload spans that alias the transport
/// payloads.
#[derive(Debug)]
pub struct Pes {
    /// The 13-bit PID that carried the packet.
    pub pid: u16,
    /// Validated wire header with its original bytes and optional 33-bit timestamps.
    pub header: PesHeader,
    /// The clock and configuration epochs in force when the packet was assembled.
    pub epochs: SourceEpochs,
    /// Byte offset of the first payload byte in this PID's elementary byte stream.
    pub elementary_offset: u64,
    /// Identifies an uninterrupted elementary byte run; unrelated to I/O or time.
    pub byte_run_epoch: u64,
    /// Total payload bytes after the header, across all spans.
    pub payload_len: usize,
    /// Where the header bytes lie in the source, one range per contiguous source run.
    pub header_source_ranges: BudgetVec<SourceRange>,
    spans: BudgetVec<PesSpan>,
}
impl Pes {
    /// Carrier-backed byte spans in elementary order, covering exactly `payload_len` bytes.
    pub fn spans(&self) -> &[PesSpan] {
        self.spans.as_slice()
    }
    pub(crate) fn is_unbounded_adts(&self) -> bool {
        self.header.declared_packet_length == 0 && stream_id::AUDIO.contains(&self.header.stream_id)
    }

    pub(crate) fn table_storage(&self) -> Result<usize> {
        crate::table_storage(&self.spans)?
            .checked_add(crate::table_storage(&self.header_source_ranges)?)
            .and_then(|bytes| bytes.checked_add(self.header.retained_storage()))
            .ok_or(Error::Overflow)
    }

    /// The payload bytes, one slice per span, in stream order.
    pub fn payload(&self) -> impl Iterator<Item = &[u8]> {
        self.spans.as_slice().iter().map(AsRef::as_ref)
    }
    /// Where each payload span lies in the source, in stream order.
    pub fn source_ranges(&self) -> impl Iterator<Item = SourceRange> + '_ {
        self.spans.as_slice().iter().map(|span| span.source)
    }
}

/// Original header, bytes and source ranges of a length-zero ADTS PES.
/// Source events own the PES, and source views borrow it.
#[derive(Clone, Copy, Debug)]
pub struct UnboundedPes<P = Pes>(pub(crate) P);

impl<P: std::borrow::Borrow<Pes>> UnboundedPes<P> {
    /// The assembled PES: original header, payload spans and source ranges.
    pub fn pes(&self) -> &Pes {
        self.0.borrow()
    }

    /// The specification error a strict reader reports for this PES.
    pub fn rejection(&self) -> Error {
        UNBOUNDED_NON_VIDEO
    }
}
