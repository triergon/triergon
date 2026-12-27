//! Sync-delimited DTS frame acquisition and publication.
use super::{
    DtsPacking, DtsSourceIdentity, DtsWordOrder, core_frame::CORE_SYNC, reader::ReaderState,
};
use crate::{check_limit, freeze_whole};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{
    Budget, BudgetVec, Bytes, Error, InputCursor, InputRequest, Result, SourceLocation, Step,
    WorkBudget,
};

/// The refusal of a frame whose words do not hold exactly its `FSIZE` + 1 bytes.
pub(super) const UNRESOLVED_EXTENT: Error =
    Error::Unsupported("DTS14 unresolved FSIZE domain or tail geometry");

pub(super) trait Framing {
    type Header: Copy;
    type HeaderFacts: Copy;
    type Unpack;
    type Frame;

    const SHORT_HEADER_AT_END: bool;
    const MEASURE_EXTENT: bool;
    const COUNT_LIMIT: &'static str;

    fn maximum_bytes(&self) -> usize;
    fn maximum_frames(&self) -> usize;
    fn probe(&self, prefix: &[u8; 18], length: usize) -> Result<Self::Header>;
    fn boundary(&self, header: Self::Header) -> Boundary;
    fn measure(
        &self,
        header: Self::Header,
        length: usize,
        source: FrameSource<'_>,
    ) -> Result<Self::HeaderFacts>;
    fn unpack(
        &self,
        pool: &Budget,
        data: Self::HeaderFacts,
        source: DtsSourceIdentity,
        raw: Bytes,
    ) -> Result<Self::Unpack>;
    fn poll(
        &self,
        job: &mut Self::Unpack,
        data: Self::HeaderFacts,
        source: FrameSource<'_>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<Self::Frame>>;
    fn published(&mut self, frame: &Self::Frame) -> usize;
}

pub(super) enum Boundary {
    Measured { packing: DtsPacking, minimum: usize },
    Exact { order: DtsWordOrder, payload: usize },
}

impl Boundary {
    fn unit_bytes(&self) -> usize {
        match self {
            Self::Measured { packing, .. } => packing.source_unit_bytes(),
            Self::Exact { .. } => 2,
        }
    }

    /// Whether `next`, the six source bytes after the `length` bytes read so far,
    /// starts the next frame. Fails once the frame holds its declared bytes and no
    /// sync follows them: none found later could end it.
    fn ends_frame(&self, next: &[u8; 6], length: usize, skipped: &mut usize) -> Result<bool> {
        let (sync, extent) = match *self {
            Self::Measured { packing, minimum } => (packing.frame_sync(next)?, length >= minimum),
            Self::Exact { order, payload } => {
                let bits = (length / 2).checked_mul(14).ok_or(Error::Overflow)?;
                let declared = payload.checked_mul(8).ok_or(Error::Overflow)?;
                let sync = normal_sync(next, order);
                if !sync && bits >= declared {
                    return Err(UNRESOLVED_EXTENT);
                }
                (sync, bits == declared)
            }
        };
        if sync && !extent {
            *skipped = skipped.checked_add(1).ok_or(Error::Overflow)?;
        }
        Ok(sync && extent)
    }

    fn complete_tail(&self, length: usize, tail: usize) -> Result<usize> {
        let partial = tail % self.unit_bytes();
        let whole = tail - partial;
        if let Self::Measured { minimum, .. } = *self {
            let span = length.checked_add(whole).ok_or(Error::Overflow)?;
            if partial != 0 && span < minimum {
                return Err(Error::Truncated);
            }
        }
        Ok(whole)
    }
}

pub(super) struct FrameSource<'a> {
    pub(super) identity: DtsSourceIdentity,
    pub(super) position: u64,
    pub(super) end: Option<SourceLocation>,
    pub(super) lookahead: &'a [u8],
    pub(super) skipped: usize,
}

#[derive(Default)]
pub(super) enum Frame<F: Framing> {
    #[default]
    Header,
    Probe,
    Body {
        header: F::Header,
        buffer: BudgetVec<u8>,
        phase: Body<F::HeaderFacts>,
    },
    Frozen {
        data: F::HeaderFacts,
        raw: Bytes,
    },
    Unpack {
        data: F::HeaderFacts,
        job: F::Unpack,
    },
    Ended(SourceLocation),
}

#[derive(Clone, Copy)]
pub(super) enum Body<Facts> {
    Reserve,
    Copy(usize),
    Scan,
    Sync,
    Append { count: usize, copied: usize },
    Measure,
    Freeze(Facts),
}

pub(super) struct Framer<F: Framing> {
    pub(super) state: ReaderState<Frame<F>>,
    pub(super) framing: F,
    pool: Budget,
    prefix: [u8; 18],
    prefix_len: usize,
    lookahead: [u8; 6],
    lookahead_len: usize,
    end: Option<SourceLocation>,
    offset: u64,
    skipped: usize,
    pub(super) completed: usize,
}

impl<F: Framing> Framer<F> {
    pub(super) fn new(cursor: InputCursor, framing: F) -> Self {
        Self {
            pool: cursor.budget().clone(),
            state: ReaderState::new(cursor),
            framing,
            prefix: [0; 18],
            prefix_len: 0,
            lookahead: [0; 6],
            lookahead_len: 0,
            end: None,
            offset: 0,
            skipped: 0,
            completed: 0,
        }
    }

    pub(super) fn reset(
        &mut self,
        offset: u64,
        unit: usize,
        misaligned: Error,
    ) -> Result<InputRequest> {
        let cursor = self.state.input.cursor()?;
        if !offset.is_multiple_of(unit as u64) {
            return Err(misaligned);
        }
        let request = cursor.reset(offset)?;
        self.state.stage = Frame::Header;
        self.prefix_len = 0;
        self.lookahead_len = 0;
        self.end = None;
        self.offset = offset;
        self.skipped = 0;
        self.completed = 0;
        Ok(request)
    }

    pub(super) fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<F::Frame>> {
        self.state.healthy()?;
        let result = self.advance(work, cancel);
        self.state.keep_error(result)
    }

    fn source<'a>(
        input: &crate::ReaderInput,
        offset: u64,
        end: Option<SourceLocation>,
        lookahead: &'a [u8],
        skipped: usize,
    ) -> FrameSource<'a> {
        FrameSource {
            identity: DtsSourceIdentity {
                source: input.source(),
                generation: input.generation(),
                offset,
            },
            position: input.position(),
            end,
            lookahead,
            skipped,
        }
    }

    fn advance(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<Step<F::Frame>> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            match &mut self.state.stage {
                Frame::Ended(end) => return Ok(Step::End(*end)),
                _ if work.remaining() == 0 => return Ok(Step::Yield),
                Frame::Header => {
                    let cursor = self.state.input.cursor()?;
                    if self.prefix_len == 0 {
                        self.offset = cursor.position();
                    } else if !F::SHORT_HEADER_AT_END
                        && self.completed >= self.framing.maximum_frames()
                    {
                        return Err(Error::Policy(F::COUNT_LIMIT));
                    }
                    match cursor.read_nonempty(&mut self.prefix[self.prefix_len..], work, cancel)? {
                        Step::Ready(count) => {
                            self.prefix_len += count.get();
                            if self.completed >= self.framing.maximum_frames() {
                                return Err(Error::Policy(F::COUNT_LIMIT));
                            }
                            if self.prefix_len == self.prefix.len() {
                                self.state.stage = Frame::Probe;
                            }
                        }
                        Step::NeedInput(request) => return Ok(Step::NeedInput(request)),
                        Step::Yield => return Ok(Step::Yield),
                        Step::End(end) if self.prefix_len == 0 => {
                            self.state.stage = Frame::Ended(end);
                            return Ok(Step::End(end));
                        }
                        Step::End(end) if F::SHORT_HEADER_AT_END => {
                            self.end = Some(end);
                            self.state.stage = Frame::Probe;
                        }
                        Step::End(_) => return Err(Error::Truncated),
                    }
                }
                Frame::Probe => {
                    work.take(1);
                    let header = self.framing.probe(&self.prefix, self.prefix_len)?;
                    self.state.stage = Frame::Body {
                        header,
                        buffer: BudgetVec::new(&self.pool),
                        phase: Body::Reserve,
                    };
                }
                Frame::Body {
                    header,
                    buffer,
                    phase,
                } => match *phase {
                    Body::Reserve => {
                        work.take(1);
                        buffer.try_reserve_exact(self.framing.maximum_bytes())?;
                        *phase = Body::Copy(0);
                    }
                    Body::Copy(copied) => {
                        let count = work.take((self.prefix_len - copied) as u64) as usize;
                        let end = copied + count;
                        buffer.extend_reserved(&self.prefix[copied..end])?;
                        *phase = if end < self.prefix_len {
                            Body::Copy(end)
                        } else if self.end.is_some() {
                            Body::Measure
                        } else {
                            Body::Scan
                        };
                    }
                    Body::Scan => {
                        match self.state.input.cursor()?.read_nonempty(
                            &mut self.lookahead[self.lookahead_len..],
                            work,
                            cancel,
                        )? {
                            Step::Ready(count) => {
                                self.lookahead_len += count.get();
                                if self.lookahead_len == self.lookahead.len() {
                                    *phase = Body::Sync;
                                }
                            }
                            Step::NeedInput(request) => return Ok(Step::NeedInput(request)),
                            Step::Yield => return Ok(Step::Yield),
                            Step::End(end) => {
                                let whole = self
                                    .framing
                                    .boundary(*header)
                                    .complete_tail(buffer.len(), self.lookahead_len)?;
                                self.end = Some(end);
                                *phase = if whole == 0 {
                                    Body::Measure
                                } else {
                                    Body::Append {
                                        count: whole,
                                        copied: 0,
                                    }
                                };
                            }
                        }
                    }
                    Body::Sync => {
                        work.take(1);
                        let boundary = self.framing.boundary(*header);
                        *phase = if boundary.ends_frame(
                            &self.lookahead,
                            buffer.len(),
                            &mut self.skipped,
                        )? {
                            Body::Measure
                        } else {
                            Body::Append {
                                count: boundary.unit_bytes(),
                                copied: 0,
                            }
                        };
                    }
                    Body::Append { count, copied } => {
                        work.take(1);
                        if copied < count {
                            let next = buffer.len().checked_add(1).ok_or(Error::Overflow)?;
                            check_limit(next, self.framing.maximum_bytes())?;
                            buffer.extend_reserved(&self.lookahead[copied..copied + 1])?;
                            *phase = Body::Append {
                                count,
                                copied: copied + 1,
                            };
                        } else {
                            self.lookahead.copy_within(count..self.lookahead_len, 0);
                            self.lookahead_len -= count;
                            *phase = if self.end.is_some() {
                                Body::Measure
                            } else {
                                Body::Scan
                            };
                        }
                    }
                    Body::Measure => {
                        if F::MEASURE_EXTENT {
                            work.take(1);
                        }
                        let source = Self::source(
                            &self.state.input,
                            self.offset,
                            self.end,
                            &self.lookahead[..self.lookahead_len],
                            self.skipped,
                        );
                        *phase =
                            Body::Freeze(self.framing.measure(*header, buffer.len(), source)?);
                    }
                    Body::Freeze(data) => {
                        work.take(1);
                        self.state.stage = Frame::Frozen {
                            data,
                            raw: freeze_whole(buffer)?,
                        };
                    }
                },
                Frame::Frozen { data, raw } => {
                    work.take(1);
                    let identity = DtsSourceIdentity {
                        source: self.state.input.source(),
                        generation: self.state.input.generation(),
                        offset: self.offset,
                    };
                    let job = self
                        .framing
                        .unpack(&self.pool, *data, identity, raw.clone())?;
                    self.state.stage = Frame::Unpack { data: *data, job };
                }
                Frame::Unpack { data, job } => {
                    let source = Self::source(
                        &self.state.input,
                        self.offset,
                        self.end,
                        &self.lookahead[..self.lookahead_len],
                        self.skipped,
                    );
                    let Some(frame) = self.framing.poll(job, *data, source, work, cancel)? else {
                        return Ok(Step::Yield);
                    };
                    self.completed = self.completed.checked_add(1).ok_or(Error::Overflow)?;
                    let length = self.framing.published(&frame);
                    self.state.stage = if let Some(end) = self.end
                        && self.lookahead_len == 0
                    {
                        Frame::Ended(end)
                    } else {
                        self.prefix[..self.lookahead_len]
                            .copy_from_slice(&self.lookahead[..self.lookahead_len]);
                        self.prefix_len = self.lookahead_len;
                        self.offset = self
                            .offset
                            .checked_add(u64::try_from(length).map_err(|_| Error::Overflow)?)
                            .ok_or(Error::Overflow)?;
                        self.lookahead_len = 0;
                        Frame::Header
                    };
                    self.skipped = 0;
                    return Ok(Step::Ready(frame));
                }
            }
        }
    }
}

fn normal_sync(source: &[u8; 6], order: DtsWordOrder) -> bool {
    let prefix = (u64::from(order.word([source[0], source[1]]) & 0x3fff) << 28)
        | (u64::from(order.word([source[2], source[3]]) & 0x3fff) << 14)
        | u64::from(order.word([source[4], source[5]]) & 0x3fff);
    prefix >> 4 == ((u64::from(CORE_SYNC) << 6) | 0x3f)
}
