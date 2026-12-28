//! Core frames of a DTS stream in any word packing, ETSI TS 102 114 V1.2.1 §5.3 and
//! V1.6.1 §5.3–5.4.2. A frame is a span of the source that starts with a core sync;
//! [`DtsFraming`] says where it ends.
use super::core_frame::{CORE_SYNC, EXTENSION_SYNC, MINIMUM_NBLKS};
use super::packing::FrameSync;
use super::reader::ReaderState;
use super::{
    DtsCoreField, DtsPackedHeader, DtsPackedLimits, DtsPackedPayload, DtsPackedPayloadJob,
    DtsPacking, DtsSourceIdentity, DtsWordOrder, inspect_header_bits, probe_core_header,
};
use crate::{BuildStep, check_limit, freeze_whole};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{
    Budget, BudgetVec, Bytes, Error, InputCursor, InputRequest, InputToken, InputWindow, Result,
    SourceCapabilities, SourceFailure, SourceId, SourceLocation, Step, WorkBudget,
};

/// How a [`DtsPackedFrameReader`] finds the end of a frame, and the packing of the
/// source. `FSIZE` + 1 counts the bytes of a frame; the reader compares it with the
/// span it finds and never reads a number of bytes derived from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DtsFraming {
    /// Normal and termination frames in any packing. A frame ends at the next core
    /// sync, or at the end of the source.
    ///
    /// In a packed stream `FSIZE` + 1 can be read as a count of source bytes or of
    /// payload bytes. A sync that comes before the smaller of the two is frame
    /// content. A later one ends the frame even when neither reading matches its
    /// length: [`DtsPackedFrameFacts::extent_relation`] reports how they compare.
    NextSync(DtsPacking),
    /// Normal frames in 14-bit words that hold exactly `FSIZE` + 1 bytes. A frame ends
    /// where its words hold that many, and a normal sync or the end of the source must
    /// follow there; a normal sync before that is frame content.
    ///
    /// Only frames of a multiple of seven bytes are read: they fill whole words, eight
    /// source bytes for every seven. Any other is [`Error::Unsupported`], which makes
    /// this narrower than 14-bit DTS in general.
    ExactWords14(DtsWordOrder),
    /// As [`ExactWords14`](Self::ExactWords14), and every frame spans as many source
    /// bytes as the first since construction or the last reset.
    ConstantWords14(DtsWordOrder),
}

impl DtsFraming {
    /// How the source stores the stream.
    pub const fn packing(self) -> DtsPacking {
        match self {
            Self::NextSync(packing) => packing,
            Self::ExactWords14(order) | Self::ConstantWords14(order) => DtsPacking::Words14(order),
        }
    }
    const fn is_exact(self) -> bool {
        !matches!(self, Self::NextSync(_))
    }
}

/// Limits of a [`DtsPackedFrameReader`]. None may be zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DtsPackedFrameLimits {
    /// The most source bytes one frame may span. The reader reserves this many for
    /// every frame, and a returned frame keeps them charged to the pool while it is
    /// held.
    pub maximum_source_frame_bytes: usize,
    /// The most bytes one frame's payload may take once its bits are packed into
    /// bytes ([`DtsPackedFrame::storage_bytes`]).
    pub maximum_storage_bytes: usize,
    /// The most frames read since construction or the last reset.
    pub maximum_frames: usize,
    /// The most bytes one input window may hold.
    pub maximum_input_window: usize,
}

/// What ended a frame of a [`DtsPackedFrameReader`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DtsFrameBoundary {
    /// The next normal sync (`SYNC`, `FTYPE` 1, `SHORT` 31) on the same source unit
    /// grid starts where this frame ends. Coded audio can hold the same 38 bits, so
    /// the sync alone does not prove that a frame starts there.
    FollowingNormalSync {
        /// Source offset of the following sync, in bytes.
        offset: u64,
    },
    /// The next termination sync (`SYNC`, `FTYPE` 0, `SHORT` 0 to 30) starts where this
    /// frame ends on the same source unit grid.
    FollowingTerminationSync {
        /// Source offset of the following sync, in bytes.
        offset: u64,
    },
    /// The source ended, as [`DtsPackedFrameReader::finish`] declared, where the frame
    /// ends or inside the source unit after it. A caller may declare the end of a part
    /// of a stream as well as of a whole one.
    ExplicitSourceEnd,
}

/// How the measured length of a frame relates to its `FSIZE`. Each reading of
/// `FSIZE` + 1 is tested on its own and neither is preferred.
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

/// What a [`DtsPackedFrameReader`] measured for one frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DtsPackedFrameFacts {
    /// Source, cursor generation and byte offset of the frame's first byte.
    pub identity: DtsSourceIdentity,
    /// The packing the frame is stored in.
    pub packing: DtsPacking,
    /// Number of payload bits the frame carries: 8, 16 or 14 for each source unit.
    pub source_payload_bits: usize,
    /// What ended the frame.
    pub boundary: DtsFrameBoundary,
    /// Number of syncs inside the frame that came too early to end it.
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

/// One frame of a [`DtsPackedFrameReader`]: its source bytes, its payload and what
/// the reader measured. It owns its bytes and outlives the reader.
#[derive(Clone, Debug)]
pub struct DtsPackedFrame {
    payload: DtsPackedPayload,
    facts: DtsPackedFrameFacts,
}

impl DtsPackedFrame {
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
    /// The payload together with its source words: the two bits a 14-bit word leaves
    /// unused and the source byte of every payload bit.
    pub fn payload(&self) -> &DtsPackedPayload {
        &self.payload
    }
    /// What the reader measured for the frame.
    pub const fn facts(&self) -> DtsPackedFrameFacts {
        self.facts
    }
}

/// Reads the core frames of a DTS stream stored in a known packing, delimited as its
/// [`DtsFraming`] says.
///
/// The stream must start with a frame. Syncs are looked for on the source unit grid:
/// every byte for [`DtsPacking::CanonicalBe`] and whole two-byte words for the other
/// packings. No sync is searched for after input that is not a frame, and extension
/// substreams are not supported. The coded audio and the checksums are not checked: a
/// returned frame is a measured span of the source, not a judgement on its content.
pub struct DtsPackedFrameReader {
    state: ReaderState<Stage>,
    pool: Budget,
    framing: DtsFraming,
    limits: DtsPackedFrameLimits,
    /// Source bytes of the first frame, which [`DtsFraming::ConstantWords14`] holds the
    /// later ones to.
    interval: Option<usize>,
    prefix: [u8; 18],
    prefix_len: usize,
    /// The bytes after the frame read so far, looked at for the next sync.
    lookahead: [u8; 6],
    lookahead_len: usize,
    end: Option<SourceLocation>,
    offset: u64,
    skipped: usize,
    completed: usize,
}

#[derive(Default)]
enum Stage {
    /// The first 18 bytes of a frame.
    #[default]
    Header,
    Probe,
    /// The storage of the frame, taken before any more of it is read.
    Reserve(FrameHeader),
    Body {
        header: FrameHeader,
        buffer: BudgetVec<u8>,
        phase: Body,
    },
    Unpack {
        header: FrameHeader,
        job: DtsPackedPayloadJob,
    },
    Ended(SourceLocation),
}

#[derive(Clone, Copy)]
enum Body {
    /// Filling the lookahead.
    Scan,
    /// The lookahead is full: the frame ends before it, or takes its first unit.
    Sync,
    /// The frame is complete.
    Freeze,
}

#[derive(Clone, Copy)]
struct FrameHeader {
    fields: DtsPackedHeader,
    /// `FSIZE` + 1.
    declared_bytes: usize,
    /// The source bytes from which on a sync ends the frame. An exact frame spans no
    /// more than these.
    extent: usize,
}

impl std::fmt::Debug for DtsPackedFrameReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DtsPackedFrameReader")
            .field("framing", &self.framing)
            .field("limits", &self.limits)
            .field("position", &self.position())
            .field("generation", &self.generation())
            .field("completed", &self.completed)
            .field("failure", &self.state.input.failure())
            .finish_non_exhaustive()
    }
}

impl DtsPackedFrameReader {
    /// A reader at offset zero of `source`. Fails with [`Error::Invalid`] when a limit
    /// is zero, and [`Error::Limit`] when a frame of `maximum_source_frame_bytes` cannot
    /// fit `pool`.
    pub fn new(
        pool: &Budget,
        source: SourceId,
        capabilities: SourceCapabilities,
        framing: DtsFraming,
        limits: DtsPackedFrameLimits,
    ) -> Result<Self> {
        if limits.maximum_source_frame_bytes == 0
            || limits.maximum_storage_bytes == 0
            || limits.maximum_frames == 0
            || limits.maximum_input_window == 0
        {
            return Err(Error::Invalid("zero DTS packed frame limit"));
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
            state: ReaderState::new(cursor),
            pool: pool.clone(),
            framing,
            limits,
            interval: None,
            prefix: [0; 18],
            prefix_len: 0,
            lookahead: [0; 6],
            lookahead_len: 0,
            end: None,
            offset: 0,
            skipped: 0,
            completed: 0,
        })
    }
    /// The request for the bytes at [`position`](Self::position). A failed reader
    /// returns the request it had open when it failed.
    pub fn request(&self) -> InputRequest {
        self.state.input.request()
    }
    /// Source offset of the next byte the reader takes from its input. After a frame
    /// that ended at a following sync it is six bytes past the frame's end: the
    /// reader has read that sync.
    pub fn position(&self) -> u64 {
        self.state.input.position()
    }
    /// Generation of the reader's input cursor, which every frame carries in its
    /// identity. [`reset`](Self::reset) starts a new one.
    pub fn generation(&self) -> u64 {
        self.state.input.generation()
    }
    /// Answers the current request with `window`, as
    /// [`InputCursor::provide`](triergon_core::InputCursor::provide) does: a refused
    /// window changes nothing. A failed reader returns its error.
    pub fn provide(&mut self, window: &InputWindow) -> Result<()> {
        self.state.input.cursor()?.provide(window)
    }
    /// Answers the current request with the end of the source, as
    /// [`InputCursor::finish`](triergon_core::InputCursor::finish) does: a source that
    /// ends before its known length fails the reader with [`Error::Truncated`]. The end
    /// of the source also ends the frame being read.
    pub fn finish(&mut self, source: SourceId, token: InputToken) -> Result<()> {
        self.state.finish(source, token)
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
        self.state.fail(source, token, failure)
    }
    /// Restarts at source offset `offset`, where a frame must start, and returns the
    /// request for the bytes there. The frame being read is dropped, the frame count
    /// and the constant frame length start again, and the cursor takes a new
    /// generation, so answers to earlier requests are refused. Frames already returned
    /// stay as they are.
    ///
    /// Fails with [`Error::Unsupported`] when `offset` is not a multiple of the
    /// packing's source unit, or the cursor's refusal of an offset it cannot serve (see
    /// [`InputCursor::reset`]). A failed reader returns its earlier error and cannot be
    /// reset.
    pub fn reset(&mut self, offset: u64) -> Result<InputRequest> {
        let cursor = self.state.input.cursor()?;
        if !offset.is_multiple_of(self.framing.packing().source_unit_bytes() as u64) {
            return Err(Error::Unsupported("DTS reset outside source unit grid"));
        }
        let request = cursor.reset(offset)?;
        self.state.stage = Stage::Header;
        self.interval = None;
        self.prefix_len = 0;
        self.lookahead_len = 0;
        self.end = None;
        self.skipped = 0;
        self.completed = 0;
        Ok(request)
    }
    /// Reads on, as far as `work` allows. [`Step::Ready`] carries the next frame, and
    /// [`Step::End`] the end of the source once the last frame is returned.
    ///
    /// One unit of work pays for each source byte read, header probed, frame buffer
    /// reserved, check for a sync and frame completed, and the unpacking costs what a
    /// [`DtsPackedPayloadJob`] does. Moving bytes already read into the frame, at most
    /// 18 at a time, costs no more. A frame costs the same however the work is divided.
    ///
    /// [`Error::Backpressure`] and [`Error::Allocation`] leave the reader as it was:
    /// free pool storage and call again. Every other error is kept and returned by all
    /// later calls:
    ///
    /// - [`Error::Cancelled`] when `cancel` is set;
    /// - [`Error::Truncated`] when the source ends inside a header or a source word;
    /// - [`Error::Limit`] when a frame exceeds a byte limit, and [`Error::Policy`] when
    ///   the frames exceed their count;
    /// - [`Error::Invalid`] when a frame starts with neither `SYNC` nor an extension
    ///   substream, or with a `SHORT` code its frame type rules out, and
    ///   [`Error::Unsupported`] when it starts with an extension substream;
    /// - for [`DtsFraming::ExactWords14`] and [`DtsFraming::ConstantWords14`], the
    ///   refusal of a header by [`probe_core_header`], and [`Error::Unsupported`] for a
    ///   frame that is not a multiple of seven bytes, that neither a normal sync nor the
    ///   end of the source follows where it holds `FSIZE` + 1 bytes, or whose length is
    ///   not the constant one.
    ///
    /// A frame whose whole source units hold its `FSIZE` + 1 bytes is returned before the
    /// part of a source unit after it is refused.
    pub fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<DtsPackedFrame>> {
        self.state.healthy()?;
        let result = self.advance(work, cancel);
        self.state.keep_error(result)
    }

    fn advance(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<DtsPackedFrame>> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            match &mut self.state.stage {
                Stage::Ended(end) => return Ok(Step::End(*end)),
                _ if work.remaining() == 0 => return Ok(Step::Yield),
                Stage::Header => {
                    let cursor = self.state.input.cursor()?;
                    if self.prefix_len == 0 {
                        self.offset = cursor.position();
                    } else if self.completed >= self.limits.maximum_frames {
                        return Err(Error::Policy("DTS packed frame count"));
                    } else if self.prefix_len == self.prefix.len() {
                        self.state.stage = Stage::Probe;
                        continue;
                    }
                    match cursor.read_nonempty(&mut self.prefix[self.prefix_len..], work, cancel)? {
                        Step::Ready(count) => self.prefix_len += count.get(),
                        Step::NeedInput(request) => return Ok(Step::NeedInput(request)),
                        Step::Yield => return Ok(Step::Yield),
                        Step::End(end) if self.prefix_len == 0 => {
                            self.state.stage = Stage::Ended(end);
                        }
                        Step::End(end) => {
                            self.end = Some(end);
                            self.state.stage = Stage::Probe;
                        }
                    }
                }
                Stage::Probe => {
                    work.take(1);
                    let header = probe(self.framing, self.limits, &self.prefix[..self.prefix_len])?;
                    self.state.stage = Stage::Reserve(header);
                }
                Stage::Reserve(header) => {
                    work.take(1);
                    let mut buffer = BudgetVec::new(&self.pool);
                    buffer.try_reserve_exact(self.limits.maximum_source_frame_bytes)?;
                    buffer.extend_reserved(&self.prefix[..self.prefix_len])?;
                    self.state.stage = Stage::Body {
                        header: *header,
                        buffer,
                        phase: if self.end.is_some() {
                            Body::Freeze
                        } else {
                            Body::Scan
                        },
                    };
                }
                Stage::Body {
                    header,
                    buffer,
                    phase,
                } => match phase {
                    Body::Scan => {
                        let target = &mut self.lookahead[self.lookahead_len..];
                        match self
                            .state
                            .input
                            .cursor()?
                            .read_nonempty(target, work, cancel)?
                        {
                            Step::Ready(count) => {
                                self.lookahead_len += count.get();
                                if self.lookahead_len == self.lookahead.len() {
                                    *phase = Body::Sync;
                                }
                            }
                            Step::NeedInput(request) => return Ok(Step::NeedInput(request)),
                            Step::Yield => return Ok(Step::Yield),
                            Step::End(end) => {
                                let unit = self.framing.packing().source_unit_bytes();
                                let partial = self.lookahead_len % unit;
                                let whole = self.lookahead_len - partial;
                                if partial != 0 && buffer.len() + whole < header.extent {
                                    return Err(Error::Truncated);
                                }
                                self.end = Some(end);
                                self.append(whole, Body::Freeze)?;
                            }
                        }
                    }
                    Body::Sync => {
                        work.take(1);
                        let sync = self
                            .framing
                            .packing()
                            .frame_sync(self.lookahead)
                            .filter(|&sync| sync == FrameSync::Normal || !self.framing.is_exact());
                        let complete = buffer.len() >= header.extent;
                        if sync.is_some() && complete {
                            *phase = Body::Freeze;
                        } else if complete && self.framing.is_exact() {
                            // No sync found later could end the frame.
                            return Err(UNRESOLVED_EXTENT);
                        } else {
                            self.skipped += usize::from(sync.is_some());
                            let unit = self.framing.packing().source_unit_bytes();
                            self.append(unit, Body::Scan)?;
                        }
                    }
                    Body::Freeze => {
                        work.take(1);
                        if self.framing.is_exact() && buffer.len() != header.extent {
                            // Where the source ends inside a word, only a complete frame
                            // before it is returned.
                            return Err(if self.lookahead_len == 0 {
                                UNRESOLVED_EXTENT
                            } else {
                                Error::Truncated
                            });
                        }
                        if self.interval.is_some_and(|first| first != buffer.len()) {
                            return Err(Error::Unsupported("DTS14 changing source-sync intervals"));
                        }
                        let job = DtsPackedPayloadJob::new(
                            &self.pool,
                            DtsSourceIdentity {
                                source: self.state.input.source(),
                                generation: self.state.input.generation(),
                                offset: self.offset,
                            },
                            freeze_whole(buffer)?,
                            self.framing.packing(),
                            DtsPackedLimits {
                                maximum_source_bytes: self.limits.maximum_source_frame_bytes,
                                maximum_storage_bytes: self.limits.maximum_storage_bytes,
                            },
                        )?;
                        self.state.stage = Stage::Unpack {
                            header: *header,
                            job,
                        };
                    }
                },
                Stage::Unpack { header, job } => {
                    let BuildStep::Ready(payload) = job.step(work, cancel)? else {
                        return Ok(Step::Yield);
                    };
                    let header = *header;
                    return self.publish(header, payload).map(Step::Ready);
                }
            }
        }
    }

    /// Moves the first `count` bytes of the lookahead to the frame, which `next` follows.
    fn append(&mut self, count: usize, next: Body) -> Result<()> {
        let Stage::Body { buffer, phase, .. } = &mut self.state.stage else {
            return Err(Error::Internal("DTS frame body"));
        };
        let maximum = self.limits.maximum_source_frame_bytes;
        if buffer.len() + count > maximum {
            // The first byte past the limit is the one refused.
            return Err(Error::Limit {
                requested: maximum + 1,
                maximum,
            });
        }
        buffer.extend_reserved(&self.lookahead[..count])?;
        self.lookahead.copy_within(count..self.lookahead_len, 0);
        self.lookahead_len -= count;
        *phase = next;
        Ok(())
    }

    /// The frame `payload` holds. The bytes read after it start the next one.
    fn publish(
        &mut self,
        header: FrameHeader,
        payload: DtsPackedPayload,
    ) -> Result<DtsPackedFrame> {
        let length = payload.source_bytes().len();
        let end = self
            .offset
            .checked_add(u64::try_from(length).map_err(|_| Error::Overflow)?)
            .ok_or(Error::Overflow)?;
        let packing = self.framing.packing();
        let boundary = match self.end {
            Some(_) => DtsFrameBoundary::ExplicitSourceEnd,
            None => match packing.frame_sync(self.lookahead) {
                Some(FrameSync::Normal) => DtsFrameBoundary::FollowingNormalSync { offset: end },
                Some(FrameSync::Termination) => {
                    DtsFrameBoundary::FollowingTerminationSync { offset: end }
                }
                None => return Err(Error::Internal("DTS frame without a boundary")),
            },
        };
        let carrier_tail = carrier_tail(&payload, header.declared_bytes)?;
        let facts = DtsPackedFrameFacts {
            identity: payload.identity(),
            packing,
            source_payload_bits: payload.valid_bits(),
            boundary,
            skipped_short_syncs: self.skipped,
            extent_relation: match (carrier_tail.is_some(), length == header.declared_bytes) {
                (true, true) => DtsExtentRelation::Both,
                (true, false) => DtsExtentRelation::PayloadWordCount,
                (false, true) => DtsExtentRelation::PhysicalByteCount,
                (false, false) => DtsExtentRelation::Neither,
            },
            carrier_tail,
            header: header.fields,
        };
        if matches!(self.framing, DtsFraming::ConstantWords14(_)) {
            self.interval = Some(length);
        }
        self.completed += 1;
        self.skipped = 0;
        self.offset = end;
        self.prefix[..self.lookahead_len].copy_from_slice(&self.lookahead[..self.lookahead_len]);
        self.prefix_len = std::mem::take(&mut self.lookahead_len);
        self.state.stage = match self.end {
            Some(end) if self.prefix_len == 0 => Stage::Ended(end),
            _ => Stage::Header,
        };
        Ok(DtsPackedFrame { payload, facts })
    }
}

/// The refusal of a frame whose words do not hold exactly its `FSIZE` + 1 bytes.
const UNRESOLVED_EXTENT: Error =
    Error::Unsupported("DTS14 unresolved FSIZE domain or tail geometry");

/// The header in `source`, the first 18 bytes of a frame or all of a shorter one.
fn probe(framing: DtsFraming, limits: DtsPackedFrameLimits, source: &[u8]) -> Result<FrameHeader> {
    check_limit(source.len(), limits.maximum_source_frame_bytes)?;
    let packing = framing.packing();
    let (bits, available) = packing.header_bits(source)?;
    let fields = inspect_header_bits(&bits, available)?;
    let declared_bytes = if framing.is_exact() {
        if source.len() < 18 {
            return Err(Error::Truncated);
        }
        let declared = probe_core_header(&bits)?.frame_bytes;
        if declared % 7 != 0 {
            return Err(Error::Unsupported("DTS14 unresolved nonzero-tail geometry"));
        }
        check_limit(declared, limits.maximum_storage_bytes)?;
        declared
    } else {
        declared_bytes(&fields)?
    };
    let payload_span =
        (declared_bytes * 8).div_ceil(packing.word_payload_bits()) * packing.source_unit_bytes();
    Ok(FrameHeader {
        fields,
        declared_bytes,
        extent: if framing.is_exact() {
            payload_span
        } else {
            declared_bytes.min(payload_span)
        },
    })
}

/// `FSIZE` + 1 of a normal or termination frame whose header is complete. Its other
/// fields may hold values the specification rules out.
fn declared_bytes(header: &DtsPackedHeader) -> Result<usize> {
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
    let declared = header.views().declared_frame_bytes;
    Ok(declared.ok_or(Error::Truncated)? as usize)
}

/// The bits of `payload` after its first `declared` bytes, when it has those and less
/// than one further source unit.
fn carrier_tail(payload: &DtsPackedPayload, declared: usize) -> Result<Option<DtsCarrierTail>> {
    let start_bit = declared.checked_mul(8).ok_or(Error::Overflow)?;
    let Some(count) = payload
        .valid_bits()
        .checked_sub(start_bit)
        .filter(|&count| count < payload.packing().word_payload_bits())
    else {
        return Ok(None);
    };
    let mut value = 0_u16;
    for bit in start_bit..payload.valid_bits() {
        value = (value << 1) | u16::from(payload.bit(bit)?);
    }
    Ok(Some(DtsCarrierTail {
        start_bit,
        bit_count: u8::try_from(count).map_err(|_| Error::Overflow)?,
        value,
    }))
}
