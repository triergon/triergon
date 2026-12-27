//! Normal core frames of a 14-bit DTS stream whose frames fill whole 14-bit words,
//! delimited by normal-frame syncs at byte-exact frame extents or by source end.
//! ETSI TS 102 114 V1.2.1 §5.3 and V1.6.1 §5.3–5.4.2.
use crate::dts::framed::{Boundary, FrameSource, Framer, Framing, UNRESOLVED_EXTENT};
use crate::dts::{
    DtsCoreHeader, DtsPackedLimits, DtsPackedPayload, DtsPackedPayloadJob, DtsPacking,
    DtsSourceIdentity, DtsWordOrder, probe_core_header,
};
use crate::{BuildStep, check_limit};
use std::sync::atomic::AtomicBool;
use triergon_core::{
    Budget, Bytes, Error, InputCursor, InputRequest, InputToken, InputWindow, Result,
    SourceCapabilities, SourceFailure, SourceId, Step, WorkBudget,
};

/// Limits of a [`Dts14SyncReader`]. None may be zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dts14SyncLimits {
    /// The most source bytes one frame may span. The reader reserves this many for
    /// every frame, and a returned frame keeps them charged to the pool while it is
    /// held.
    pub maximum_physical_frame_bytes: usize,
    /// The most bytes one unpacked frame may hold: its `FSIZE` + 1.
    pub maximum_canonical_frame_bytes: usize,
    /// The most frames read since construction or the last reset.
    pub maximum_frames: usize,
    /// The most bytes one input window may hold.
    pub maximum_input_window: usize,
}

/// What ended a frame of a [`Dts14SyncReader`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dts14BoundaryEvidence {
    /// The next normal sync (`SYNC`, `FTYPE` 1, `SHORT` 31) starts where this frame
    /// ends. The reader has read it; its bytes are not part of this frame.
    FollowingNormalSync {
        /// Source offset of the following sync, in bytes.
        physical_offset: u64,
    },
    /// The source ended, as [`Dts14SyncReader::finish`] declared, where the frame ends
    /// or one byte after it. A caller may declare the end of a part of a stream as well
    /// as of a whole one.
    ExplicitSourceEnd,
}

/// What a [`Dts14SyncReader`] measured for one frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dts14SyncFacts {
    /// Source, cursor generation and byte offset of the frame's first byte.
    pub identity: DtsSourceIdentity,
    /// Byte order of the source's 16-bit words.
    pub word_order: DtsWordOrder,
    /// Length of the frame in source bytes: two for each 14-bit word.
    pub physical_bytes: usize,
    /// Length of the unpacked frame in bytes, equal to `FSIZE` + 1.
    pub payload_bytes: usize,
    /// What ended the frame.
    pub boundary: Dts14BoundaryEvidence,
    /// Number of normal syncs inside the frame. They did not end it because the
    /// words before them did not hold `FSIZE` + 1 bytes.
    pub skipped_interior_syncs: usize,
    /// The frame's header, read from its first 18 source bytes.
    pub header: DtsCoreHeader,
}

/// One frame of a [`Dts14SyncReader`]: its source bytes, the unpacked frame and what
/// the reader measured. It owns its bytes and outlives the reader. The frame is a
/// complete span of the source with a checked header and length; its coded audio
/// and checksums are not checked, and nothing says a decoder accepts it.
#[derive(Clone, Debug)]
pub struct Dts14SyncFrame {
    payload: DtsPackedPayload,
    facts: Dts14SyncFacts,
}

impl Dts14SyncFrame {
    /// The frame as the source stores it: 16-bit words carrying 14 bits each.
    pub fn physical_bytes(&self) -> &Bytes {
        self.payload.source_bytes()
    }
    /// The unpacked frame: `FSIZE` + 1 bytes that start with the 32-bit `SYNC`.
    pub fn canonical_bytes(&self) -> &Bytes {
        self.payload.storage_bytes()
    }
    /// The unpacked payload together with its source words: the two bits each word
    /// leaves unused and the source byte of every payload bit.
    pub fn payload(&self) -> &DtsPackedPayload {
        &self.payload
    }
    /// What the reader measured for the frame.
    pub const fn facts(&self) -> Dts14SyncFacts {
        self.facts
    }
}

/// Reads the normal core frames of a 14-bit DTS stream: 16-bit words in a given byte
/// order, each carrying 14 bits of the frame in its low bits.
///
/// The stream must start with a frame. A frame ends at the next normal sync (`SYNC`,
/// `FTYPE` 1, `SHORT` 31) found where the words read so far hold exactly `FSIZE` + 1
/// bytes, or at the end of the source. `FSIZE` is only compared with the length
/// found; the reader never reads a number of bytes derived from it. A normal sync
/// anywhere else is frame content, counted in
/// [`Dts14SyncFacts::skipped_interior_syncs`].
///
/// A frame that holds `FSIZE` + 1 bytes with neither of the two after it is refused
/// there, before anything more is read.
///
/// Only frames of a multiple of seven bytes are read: they fill whole words, eight
/// source bytes for every seven. Any other frame is [`Error::Unsupported`], which
/// makes this narrower than 14-bit DTS in general. A reader from [`new`](Self::new)
/// also requires every frame to span as many source bytes as the first; one from
/// [`per_frame`](Self::per_frame) lets each frame have its own length.
pub struct Dts14SyncReader {
    inner: Framer<Layout>,
}

struct Layout {
    order: DtsWordOrder,
    interval: Interval,
    limits: Dts14SyncLimits,
}

/// Which source lengths a reader accepts for its frames.
#[derive(Clone, Copy, Debug)]
enum Interval {
    /// Each frame has its own length.
    PerFrame,
    /// Every frame is as long as the first, once that is read.
    Fixed(Option<usize>),
}

impl std::fmt::Debug for Dts14SyncReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dts14SyncReader")
            .field("order", &self.inner.framing.order)
            .field("limits", &self.inner.framing.limits)
            .field("interval", &self.inner.framing.interval)
            .field("position", &self.position())
            .field("generation", &self.generation())
            .field("completed", &self.inner.completed)
            .field("failure", &self.inner.state.input.failure())
            .finish_non_exhaustive()
    }
}

impl Dts14SyncReader {
    /// A reader at offset zero of `source`, whose words are in `order` and whose
    /// frames all span the same number of source bytes. A frame of another length
    /// than the first since construction or the last reset is
    /// [`Error::Unsupported`].
    ///
    /// Fails with [`Error::Invalid`] when a limit is zero, and [`Error::Limit`] when a
    /// frame of `maximum_physical_frame_bytes` cannot fit `pool`.
    pub fn new(
        pool: &Budget,
        source: SourceId,
        capabilities: SourceCapabilities,
        order: DtsWordOrder,
        limits: Dts14SyncLimits,
    ) -> Result<Self> {
        if limits.maximum_physical_frame_bytes == 0
            || limits.maximum_canonical_frame_bytes == 0
            || limits.maximum_frames == 0
            || limits.maximum_input_window == 0
        {
            return Err(Error::Invalid("zero DTS14 source-sync policy"));
        }
        let raw_owner = limits
            .maximum_physical_frame_bytes
            .checked_add(Bytes::owner_overhead_bytes())
            .and_then(|v| v.checked_add(Budget::control_storage_bytes()))
            .ok_or(Error::Overflow)?;
        check_limit(raw_owner, pool.limit())?;
        let cursor = InputCursor::new(pool, source, capabilities, limits.maximum_input_window)?;
        let layout = Layout {
            order,
            interval: Interval::Fixed(None),
            limits,
        };
        Ok(Self {
            inner: Framer::new(cursor, layout),
        })
    }

    /// Generation of the reader's input cursor, which every frame carries in its
    /// identity. [`reset`](Self::reset) starts a new one.
    pub fn generation(&self) -> u64 {
        self.inner.state.input.generation()
    }
    /// Source offset of the next byte the reader takes from its input. After a frame
    /// that ended at a following sync it is six bytes past the frame's end: the
    /// reader has read that sync.
    pub fn position(&self) -> u64 {
        self.inner.state.input.position()
    }
    /// A reader like one from [`new`](Self::new), except that each frame has its own
    /// length (ETSI TS 102 114 V1.6.1 5.3), checked with every source bit of the frame
    /// for that frame alone: a payload that does not end on a byte boundary or does
    /// not hold `FSIZE` + 1 bytes is [`Error::Unsupported`].
    ///
    /// Fails as [`new`](Self::new) does.
    pub fn per_frame(
        pool: &Budget,
        source: SourceId,
        capabilities: SourceCapabilities,
        order: DtsWordOrder,
        limits: Dts14SyncLimits,
    ) -> Result<Self> {
        let mut reader = Self::new(pool, source, capabilities, order, limits)?;
        reader.inner.framing.interval = Interval::PerFrame;
        Ok(reader)
    }

    /// The request for the bytes at [`position`](Self::position). A failed reader
    /// returns the request it had open when it failed.
    pub fn request(&self) -> InputRequest {
        self.inner.state.input.request()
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
    /// starts again, a reader from [`new`](Self::new) takes its frame length from the
    /// next frame, and the cursor takes a new generation, so answers to earlier
    /// requests are refused. Frames already returned stay as they are.
    ///
    /// Fails with [`Error::Unsupported`] when `offset` is odd, or the cursor's refusal
    /// of an offset it cannot serve (see [`InputCursor::reset`]). A failed reader
    /// returns its earlier error and cannot be reset.
    pub fn reset(&mut self, offset: u64) -> Result<InputRequest> {
        let request = self.inner.reset(
            offset,
            2,
            Error::Unsupported("DTS14 reset outside the source word grid"),
        )?;
        if let Interval::Fixed(first) = &mut self.inner.framing.interval {
            *first = None;
        }
        Ok(request)
    }

    /// Reads on, as far as `work` allows. [`Step::Ready`] carries the next frame, and
    /// [`Step::End`] the end of the source once the last frame is returned.
    ///
    /// [`Error::Backpressure`] and [`Error::Allocation`] leave the reader as it was:
    /// free pool storage and call again. Every other error is kept and returned by all
    /// later calls: [`Error::Cancelled`] when `cancel` is set, the refusal of a frame's
    /// header by [`probe_core_header`], [`Error::Unsupported`] for a frame that is not
    /// a multiple of seven bytes, that neither a normal sync nor the end of the source
    /// follows where it holds `FSIZE` + 1 bytes, or whose length a reader from
    /// [`new`](Self::new) does not accept,
    /// [`Error::Truncated`] when the source ends inside a header or a word, and
    /// [`Error::Limit`] when a frame exceeds its byte limit and [`Error::Policy`] when
    /// the frame count exceeds its limit. A frame
    /// whose whole words hold exactly its `FSIZE` + 1 bytes is returned before the byte
    /// of a word after it is refused.
    pub fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<Dts14SyncFrame>> {
        self.inner.step(work, cancel)
    }
}

pub(crate) fn header_payload(source: &[u8; 18], order: DtsWordOrder) -> [u8; 15] {
    // Fixed 120-bit stack probe. Complete source words stay in the raw owner.
    let mut output = [0_u8; 15];
    for bit in 0..120_usize {
        let at = (bit / 14) * 2;
        let value = (order.word([source[at], source[at + 1]]) >> (13 - bit % 14)) & 1;
        output[bit / 8] |= (value as u8) << (7 - bit % 8);
    }
    output
}

impl Framing for Layout {
    type Header = DtsCoreHeader;
    type HeaderFacts = Dts14SyncFacts;
    type Frame = Dts14SyncFrame;
    type Unpack = DtsPackedPayloadJob;

    const SHORT_HEADER_AT_END: bool = false;
    const MEASURE_EXTENT: bool = true;
    const COUNT_LIMIT: &'static str = "DTS sync frame count";

    fn maximum_bytes(&self) -> usize {
        self.limits.maximum_physical_frame_bytes
    }

    fn maximum_frames(&self) -> usize {
        self.limits.maximum_frames
    }

    fn probe(&self, prefix: &[u8; 18], length: usize) -> Result<DtsCoreHeader> {
        let header = probe_core_header(&header_payload(prefix, self.order))?;
        if header.frame_bytes % 7 != 0 {
            return Err(Error::Unsupported("DTS14 unresolved nonzero-tail geometry"));
        }
        check_limit(
            header.frame_bytes,
            self.limits.maximum_canonical_frame_bytes,
        )?;
        check_limit(length, self.limits.maximum_physical_frame_bytes)?;
        Ok(header)
    }

    fn boundary(&self, header: Self::Header) -> Boundary {
        Boundary::Exact {
            order: self.order,
            payload: header.frame_bytes,
        }
    }

    fn measure(
        &self,
        header: Self::Header,
        length: usize,
        source: FrameSource<'_>,
    ) -> Result<Self::HeaderFacts> {
        let bits = (length / 2).checked_mul(14).ok_or(Error::Overflow)?;
        if !length.is_multiple_of(2) || !bits.is_multiple_of(8) || bits / 8 != header.frame_bytes {
            // Where the source ends inside a word, only a complete frame
            // before it is returned.
            return Err(if source.lookahead.is_empty() {
                UNRESOLVED_EXTENT
            } else {
                Error::Truncated
            });
        }
        if matches!(self.interval, Interval::Fixed(Some(first)) if first != length) {
            return Err(Error::Unsupported("DTS14 changing source-sync intervals"));
        }
        let end = source
            .identity
            .offset
            .checked_add(u64::try_from(length).map_err(|_| Error::Overflow)?)
            .ok_or(Error::Overflow)?;
        let boundary = if let Some(source_end) = source.end {
            let tail = u64::try_from(source.lookahead.len()).map_err(|_| Error::Overflow)?;
            debug_assert_eq!(end.checked_add(tail), Some(source_end.offset));
            Dts14BoundaryEvidence::ExplicitSourceEnd
        } else {
            debug_assert_eq!(source.lookahead.len(), 6);
            debug_assert_eq!(Some(source.position), end.checked_add(6));
            Dts14BoundaryEvidence::FollowingNormalSync {
                physical_offset: end,
            }
        };
        Ok(Dts14SyncFacts {
            identity: source.identity,
            word_order: self.order,
            physical_bytes: length,
            payload_bytes: bits / 8,
            boundary,
            skipped_interior_syncs: source.skipped,
            header,
        })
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
            DtsPacking::Words14(self.order),
            DtsPackedLimits {
                maximum_source_bytes: self.limits.maximum_physical_frame_bytes,
                maximum_storage_bytes: self.limits.maximum_canonical_frame_bytes,
            },
        )
    }

    fn poll(
        &self,
        job: &mut Self::Unpack,
        data: Self::HeaderFacts,
        _source: FrameSource<'_>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<Self::Frame>> {
        let BuildStep::Ready(payload) = job.step(work, cancel)? else {
            return Ok(None);
        };
        debug_assert_eq!(payload.valid_bits(), data.payload_bytes * 8);
        Ok(Some(Dts14SyncFrame {
            payload,
            facts: data,
        }))
    }

    fn published(&mut self, frame: &Self::Frame) -> usize {
        let length = frame.facts.physical_bytes;
        if let Interval::Fixed(first) = &mut self.interval {
            *first = Some(length);
        }
        length
    }
}
