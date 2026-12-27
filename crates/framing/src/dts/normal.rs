//! Core frames of a DTS stream in any word packing, ETSI TS 102 114 §5.3 and
//! §5.4.2. A frame is the span from one core sync to the next; how its length
//! relates to `FSIZE` is reported, and neither shows that the coded audio is valid.
use crate::dts::core_frame::{CORE_SYNC, EXTENSION_SYNC, MINIMUM_NBLKS};
use crate::dts::framed::{Boundary, FrameSource, Framer, Framing};
use crate::dts::{
    DtsCoreField, DtsPackedHeader, DtsPackedLimits, DtsPackedPayload, DtsPackedPayloadJob,
    DtsPacking, DtsSourceIdentity, inspect_header_bits,
};
use crate::{BuildStep, check_limit};
use std::sync::atomic::AtomicBool;
use triergon_core::{
    Budget, Bytes, Error, InputCursor, InputRequest, InputToken, InputWindow, Result,
    SourceCapabilities, SourceFailure, SourceId, Step, WorkBudget,
};

/// Limits of a [`DtsNormalSourceReader`]. None may be zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DtsNormalLimits {
    /// The most source bytes one frame may span, from its sync to the next. The
    /// reader reserves this many for every frame, and a returned frame keeps them
    /// charged to the pool while it is held.
    pub maximum_source_frame_bytes: usize,
    /// The most bytes one frame's payload may take once its bits are packed into
    /// bytes ([`DtsNormalSourceFrame::storage_bytes`]).
    pub maximum_storage_bytes: usize,
    /// The most frames read since construction or the last reset.
    pub maximum_frames: usize,
    /// The most bytes one input window may hold.
    pub maximum_input_window: usize,
}

/// What ended a frame of a [`DtsNormalSourceReader`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DtsNormalBoundary {
    /// The next normal sync (`SYNC`, `FTYPE` 1, `SHORT` 31) on the same source unit
    /// grid starts where this frame ends. Coded audio can hold the same 38 bits, so
    /// the sync alone does not prove that a frame starts there.
    FollowingNormalSync {
        /// Source offset of the following sync, in bytes.
        offset: u64,
    },
    /// The next termination sync (`SYNC`, `FTYPE` 0, `SHORT` 0 to 30)
    /// starts where this frame ends on the same source unit grid.
    FollowingTerminationSync {
        /// Source offset of the following sync, in bytes.
        offset: u64,
    },
    /// The source ended, as [`DtsNormalSourceReader::finish`] declared, where the frame
    /// ends or inside the source unit after it. A caller may declare the end of a part
    /// of a stream as well as of a whole one.
    ExplicitSourceEnd,
}

/// How the measured length of a frame relates to its `FSIZE`. `FSIZE` + 1 counts the
/// bytes of a frame; in a packed stream that can be read as a count of source bytes
/// or of payload bytes. Each reading is tested on its own and neither is preferred.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DtsExtentRelation {
    /// Both readings hold.
    Both,
    /// The frame's payload holds `FSIZE` + 1 bytes and less than one further source
    /// unit of payload bits.
    PayloadWordCount,
    /// The frame spans exactly `FSIZE` + 1 source bytes.
    PhysicalByteCount,
    /// Neither reading holds.
    Neither,
}

/// The payload bits a frame carries after its `FSIZE` + 1 payload bytes. There are
/// fewer of them than one source unit carries. Whether they are valid, and what they
/// mean, is not established.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DtsCarrierTail {
    /// Index of the first tail bit in the frame's payload: `8 * (FSIZE + 1)`.
    pub start_bit: usize,
    /// Tail bits, fewer than one source unit's payload of 8, 14 or 16 bits.
    /// Zero when the payload ends with its byte `FSIZE`.
    pub bit_count: u8,
    /// The tail bits in stream order, the last of them in bit 0.
    pub value: u16,
}

/// What a [`DtsNormalSourceReader`] measured for one frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DtsNormalFacts {
    /// Source, cursor generation and byte offset of the frame's first byte.
    pub identity: DtsSourceIdentity,
    /// The packing the frame is stored in.
    pub packing: DtsPacking,
    source_bytes: usize,
    /// Number of payload bits the frame carries: 8, 16 or 14 for each source unit.
    pub source_payload_bits: usize,
    storage_bytes: usize,
    /// What ended the frame.
    pub boundary: DtsNormalBoundary,
    /// Number of normal or termination syncs that did not end the frame because fewer
    /// than `FSIZE` + 1 source bytes preceded them.
    pub skipped_short_syncs: usize,
    /// How the frame's length relates to `FSIZE`.
    pub extent_relation: DtsExtentRelation,
    /// The payload bits after `FSIZE` + 1 bytes. `None` unless the payload reading of
    /// `FSIZE` holds ([`DtsExtentRelation::Both`] or
    /// [`DtsExtentRelation::PayloadWordCount`]).
    pub carrier_tail: Option<DtsCarrierTail>,
    /// The header fields, read from at most the first 120 payload bits of the
    /// frame's first 18 source bytes.
    pub header: DtsPackedHeader,
}

/// One frame of a [`DtsNormalSourceReader`]: its source bytes, its payload and what
/// the reader measured. It owns its bytes and outlives the reader.
#[derive(Clone, Debug)]
pub struct DtsNormalSourceFrame {
    payload: DtsPackedPayload,
    facts: DtsNormalFacts,
}
impl DtsNormalSourceFrame {
    /// The frame as the source stores it.
    pub fn source_bytes(&self) -> &Bytes {
        self.payload.source_bytes()
    }
    /// The frame's payload bits packed into bytes, the first bit in the high bit of
    /// byte 0 and the last byte padded with zero bits. For
    /// [`DtsPacking::CanonicalBe`] these are the source bytes.
    pub fn storage_bytes(&self) -> &Bytes {
        self.payload.storage_bytes()
    }
    /// What the reader measured for the frame.
    pub const fn facts(&self) -> DtsNormalFacts {
        self.facts
    }
}

#[derive(Clone, Copy)]
struct FrameHeader {
    fields: DtsPackedHeader,
    declared_bytes: usize,
    shortest_source_extent: usize,
}

/// Reads the core frames of a DTS stream stored in any of the four
/// [`DtsPacking`]s, each frame with its own measured length.
///
/// The stream must start with a normal or termination sync. A
/// frame ends at the next such sync on the source unit grid, or at the end of the
/// source. Source units are bytes for [`DtsPacking::CanonicalBe`] and whole two-byte
/// words for the other packings. A sync that follows fewer than `FSIZE` + 1
/// source bytes, the smaller of the two extents `FSIZE` can describe, is kept as
/// frame content and counted in [`DtsNormalFacts::skipped_short_syncs`]. A later one
/// ends the frame even when neither extent matches the frame's length;
/// [`DtsNormalFacts::extent_relation`] reports that relation as it is.
///
/// The packing states how the source stores the stream; it does not select a reading
/// of `FSIZE`. Extension substreams are not supported, no sync
/// is searched for after input that is not a frame, and the coded audio is not
/// checked: a returned frame is a measured span of the source, not a judgement on
/// its content.
pub struct DtsNormalSourceReader {
    inner: Framer<Layout>,
}

struct Layout {
    packing: DtsPacking,
    limits: DtsNormalLimits,
}

impl std::fmt::Debug for DtsNormalSourceReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DtsNormalSourceReader")
            .field("packing", &self.inner.framing.packing)
            .field("limits", &self.inner.framing.limits)
            .field("position", &self.position())
            .field("generation", &self.generation())
            .field("completed", &self.inner.completed)
            .field("failure", &self.inner.state.input.failure())
            .finish_non_exhaustive()
    }
}

impl DtsNormalSourceReader {
    /// A reader at offset zero of `source`, whose stream is stored in `packing`. Fails
    /// with [`Error::Invalid`] when a limit is zero, and [`Error::Limit`] when a frame
    /// of `maximum_source_frame_bytes` cannot fit `pool`.
    pub fn new(
        pool: &Budget,
        source: SourceId,
        capabilities: SourceCapabilities,
        packing: DtsPacking,
        limits: DtsNormalLimits,
    ) -> Result<Self> {
        if limits.maximum_source_frame_bytes == 0
            || limits.maximum_storage_bytes == 0
            || limits.maximum_frames == 0
            || limits.maximum_input_window == 0
        {
            return Err(Error::Invalid("zero DTS normal source policy"));
        }
        // The frame's storage is reserved whole while it is empty, so no copied
        // bytes ever move.
        let minimum = limits
            .maximum_source_frame_bytes
            .checked_add(Bytes::owner_overhead_bytes())
            .and_then(|v| v.checked_add(Budget::control_storage_bytes()))
            .ok_or(Error::Overflow)?;
        check_limit(minimum, pool.limit())?;
        let cursor = InputCursor::new(pool, source, capabilities, limits.maximum_input_window)?;
        Ok(Self {
            inner: Framer::new(cursor, Layout { packing, limits }),
        })
    }
    /// The next source byte request. A failed reader returns the request it had open
    /// when it failed.
    pub fn request(&self) -> InputRequest {
        self.inner.state.input.request()
    }
    fn position(&self) -> u64 {
        self.inner.state.input.position()
    }
    /// Generation of the reader's input cursor, which every frame carries in its
    /// identity. [`reset`](Self::reset) starts a new one.
    pub fn generation(&self) -> u64 {
        self.inner.state.input.generation()
    }
    /// Answers the current request with `window`, as
    /// [`InputCursor::provide`](triergon_core::InputCursor::provide) does: a refused
    /// window changes nothing. A failed reader returns its error.
    pub fn provide(&mut self, window: &InputWindow) -> Result<()> {
        self.inner.state.input.cursor()?.provide(window)
    }
    /// Answers the current request with the end of the source, as
    /// [`InputCursor::finish`](triergon_core::InputCursor::finish) does: a source that
    /// ends before its known length fails the reader with [`Error::Truncated`]. The end
    /// of the source also ends the frame being read.
    pub fn finish(&mut self, source: SourceId, token: InputToken) -> Result<()> {
        self.inner.state.finish(source, token)
    }
    /// Answers the current request with a failure, as
    /// [`InputCursor::fail`](triergon_core::InputCursor::fail) does: every later call
    /// returns [`Error::Transport`] or [`Error::Cancelled`], as `failure` says. The
    /// bytes read so far never become a frame.
    pub fn fail(
        &mut self,
        source: SourceId,
        token: InputToken,
        failure: SourceFailure,
    ) -> Result<()> {
        self.inner.state.fail(source, token, failure)
    }
    /// Restarts at source offset `offset`, where a frame must start, and returns the
    /// request for the bytes there. The frame being read is dropped, the frame count
    /// starts again and the cursor takes a new generation, so answers to earlier
    /// requests are refused. Frames already returned stay as they are.
    ///
    /// Fails with [`Error::Unsupported`] when `offset` is not a multiple of the
    /// packing's source unit, or the cursor's refusal of an offset it cannot serve (see
    /// [`InputCursor::reset`]). A failed reader returns its earlier error and cannot be
    /// reset.
    pub fn reset(&mut self, offset: u64) -> Result<InputRequest> {
        self.inner.reset(
            offset,
            self.inner.framing.packing.source_unit_bytes(),
            Error::Unsupported("DTS reset outside source unit grid"),
        )
    }
    /// Reads on, as far as `work` allows. [`Step::Ready`] carries the next frame, and
    /// [`Step::End`] the end of the source once the last frame is returned.
    ///
    /// [`Error::Backpressure`] and [`Error::Allocation`] leave the reader as it was:
    /// free pool storage and call again. Every other error is kept and returned by all
    /// later calls: [`Error::Cancelled`] when `cancel` is set, [`Error::Invalid`] when
    /// the stream starts neither with `SYNC` nor with an extension substream, or with a
    /// `SHORT` code the frame type rules out, [`Error::Unsupported`] when it starts with
    /// an extension substream, [`Error::Truncated`] when the source ends inside a header
    /// or a source word, [`Error::Limit`] when a frame exceeds its byte limit, and
    /// [`Error::Policy`] when the configured frame count is exhausted. A frame
    /// whose whole source units hold its `FSIZE` + 1 bytes is returned before the
    /// part of a source unit after it is refused.
    pub fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<DtsNormalSourceFrame>> {
        self.inner.step(work, cancel)
    }
}

impl Layout {
    /// What the reader measured for a frame whose payload the job returned.
    fn facts(
        &self,
        header: FrameHeader,
        payload: &DtsPackedPayload,
        source: FrameSource<'_>,
    ) -> Result<DtsNormalFacts> {
        let declared = header.declared_bytes;
        let declared_bits = declared.checked_mul(8).ok_or(Error::Overflow)?;
        let surplus = payload.valid_bits().checked_sub(declared_bits);
        let carrier_tail = if let Some(count) =
            surplus.filter(|&count| count < self.packing.word_payload_bits())
        {
            let mut value = 0_u16;
            for bit in declared_bits..payload.valid_bits() {
                value = (value << 1) | u16::from(payload.bit(bit)?);
            }
            Some(DtsCarrierTail {
                start_bit: declared_bits,
                bit_count: u8::try_from(count).map_err(|_| Error::Overflow)?,
                value,
            })
        } else {
            None
        };
        let extent_relation = match (
            carrier_tail.is_some(),
            payload.source_bytes().len() == declared,
        ) {
            (true, true) => DtsExtentRelation::Both,
            (true, false) => DtsExtentRelation::PayloadWordCount,
            (false, true) => DtsExtentRelation::PhysicalByteCount,
            (false, false) => DtsExtentRelation::Neither,
        };
        let end = source
            .identity
            .offset
            .checked_add(u64::try_from(payload.source_bytes().len()).map_err(|_| Error::Overflow)?)
            .ok_or(Error::Overflow)?;
        let boundary = if let Some(source_end) = source.end {
            // A part of a source unit can follow the frame.
            let tail = u64::try_from(source.lookahead.len()).map_err(|_| Error::Overflow)?;
            debug_assert_eq!(end.checked_add(tail), Some(source_end.offset));
            DtsNormalBoundary::ExplicitSourceEnd
        } else {
            debug_assert_eq!(source.lookahead.len(), 6);
            debug_assert_eq!(Some(source.position), end.checked_add(6));
            if self.packing.bit(source.lookahead, 32)? == 1 {
                DtsNormalBoundary::FollowingNormalSync { offset: end }
            } else {
                DtsNormalBoundary::FollowingTerminationSync { offset: end }
            }
        };
        Ok(DtsNormalFacts {
            identity: payload.identity(),
            packing: self.packing,
            source_bytes: payload.source_bytes().len(),
            source_payload_bits: payload.valid_bits(),
            storage_bytes: payload.storage_bytes().len(),
            boundary,
            skipped_short_syncs: source.skipped,
            extent_relation,
            carrier_tail,
            header: header.fields,
        })
    }
}

impl Framing for Layout {
    type Header = FrameHeader;
    type HeaderFacts = FrameHeader;
    type Frame = DtsNormalSourceFrame;
    type Unpack = DtsPackedPayloadJob;

    const SHORT_HEADER_AT_END: bool = true;
    const MEASURE_EXTENT: bool = false;
    const COUNT_LIMIT: &'static str = "DTS normal frame count";

    fn maximum_bytes(&self) -> usize {
        self.limits.maximum_source_frame_bytes
    }

    fn maximum_frames(&self) -> usize {
        self.limits.maximum_frames
    }

    fn probe(&self, prefix: &[u8; 18], length: usize) -> Result<FrameHeader> {
        check_limit(length, self.limits.maximum_source_frame_bytes)?;
        let bits = self.packing.payload_bits(length)?;
        let mut stack = [0_u8; 15];
        for bit in 0..bits.min(120) {
            stack[bit / 8] |= self.packing.bit(&prefix[..length], bit)? << (7 - bit % 8);
        }
        let header = inspect_header_bits(&stack, bits.min(120))?;
        match header.value(DtsCoreField::Sync) {
            Some(CORE_SYNC) => {}
            None => return Err(Error::Truncated),
            Some(EXTENSION_SYNC) => {
                return Err(Error::Unsupported("DTS extension-substream input"));
            }
            Some(_) => return Err(Error::Invalid("DTS normal source sync")),
        }
        match (
            header.value(DtsCoreField::Normal),
            header.value(DtsCoreField::Short),
        ) {
            (None, _) | (_, None) => return Err(Error::Truncated),
            (Some(1), Some(31)) => {}
            (Some(0), Some(0..=30)) => {
                if header
                    .value(DtsCoreField::BlockCount)
                    .is_some_and(|n| n < MINIMUM_NBLKS)
                {
                    return Err(Error::Invalid("DTS termination block count"));
                }
            }
            // A normal frame has SHORT 31 and a termination frame 0 to 30
            // (ETSI TS 102 114 V1.6.1 Table 5-3).
            _ => return Err(Error::Invalid("DTS frame type and SHORT disagree")),
        }
        if !header.syntax_complete() {
            return Err(Error::Truncated);
        }
        let declared_bytes = header
            .views()
            .declared_frame_bytes
            .ok_or(Error::Truncated)? as usize;
        let width = self.packing.word_payload_bits();
        let payload_span = (declared_bytes * 8).div_ceil(width) * self.packing.source_unit_bytes();
        Ok(FrameHeader {
            fields: header,
            declared_bytes,
            shortest_source_extent: declared_bytes.min(payload_span),
        })
    }

    fn boundary(&self, header: Self::Header) -> Boundary {
        Boundary::Measured {
            packing: self.packing,
            minimum: header.shortest_source_extent,
        }
    }

    fn measure(
        &self,
        header: Self::Header,
        _length: usize,
        _source: FrameSource<'_>,
    ) -> Result<Self::HeaderFacts> {
        Ok(header)
    }

    fn unpack(
        &self,
        pool: &Budget,
        _data: Self::HeaderFacts,
        source: DtsSourceIdentity,
        raw: Bytes,
    ) -> Result<Self::Unpack> {
        DtsPackedPayloadJob::new(
            pool,
            source,
            raw,
            self.packing,
            DtsPackedLimits {
                maximum_source_bytes: self.limits.maximum_source_frame_bytes,
                maximum_storage_bytes: self.limits.maximum_storage_bytes,
            },
        )
    }

    fn poll(
        &self,
        job: &mut Self::Unpack,
        data: Self::HeaderFacts,
        source: FrameSource<'_>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<Self::Frame>> {
        let BuildStep::Ready(payload) = job.step(work, cancel)? else {
            return Ok(None);
        };
        let facts = self.facts(data, &payload, source)?;
        Ok(Some(DtsNormalSourceFrame { payload, facts }))
    }

    fn published(&mut self, frame: &Self::Frame) -> usize {
        frame.facts.source_bytes
    }
}
