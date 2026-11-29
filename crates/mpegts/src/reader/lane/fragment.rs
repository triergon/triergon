//! Bytes no framer accepted and unfinished tails after logical EOF.
use super::*;

#[derive(Default)]
pub(super) struct VideoResidueScan {
    piece: usize,
    cursor: SpanCursor,
    zeroes: u8,
}

impl VideoResidueScan {
    pub(super) fn step(
        &mut self,
        pieces: &[Piece],
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        while let Some(piece) = pieces.get(self.piece) {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let Some(span) = piece.source.pes().spans().get(self.cursor.span) else {
                if !work.try_charge(1) {
                    return Ok(false);
                }
                self.piece += 1;
                self.cursor.span = 0;
                continue;
            };
            let bytes = span.as_ref();
            if self.cursor.offset == bytes.len() {
                if !work.try_charge(1) {
                    return Ok(false);
                }
                self.cursor.next_span();
                continue;
            }
            let count = work.take((bytes.len() - self.cursor.offset).min(4096) as u64) as usize;
            if count == 0 {
                return Ok(false);
            }
            for byte in &bytes[self.cursor.offset..self.cursor.offset + count] {
                if *byte == 0 {
                    self.zeroes = (self.zeroes + 1).min(2);
                } else {
                    if *byte == 1 && self.zeroes == 2 {
                        return Err(ANNEX_B_LEADING_BYTES);
                    }
                    self.zeroes = 0;
                }
            }
            self.cursor.offset += count;
        }
        Ok(true)
    }
}

pub(super) enum ResidueScan {
    Video(VideoResidueScan),
    Audio(unframed_audio::Scan),
}

#[derive(Clone, Copy)]
pub(super) enum UnframedKind {
    Video,
    Audio(PrivateAudioCarriage),
}

#[derive(Clone, Copy)]
pub(super) enum FragmentKind {
    Audio,
    Unframed(UnframedKind),
}

impl FragmentKind {
    fn publication_bytes(self) -> Result<usize> {
        match self {
            Self::Audio => Shared::<PacketData>::allocation_bytes(),
            Self::Unframed(_) => Shared::<UnframedData>::allocation_bytes(),
        }
    }
}

// Only validated PES spans enter this copy, after logical EOF. Keeping the
// copy separate makes every allocation and yield retryable.
pub(super) struct Incomplete {
    pub(super) kind: FragmentKind,
    pub(super) range: Range<u64>,
    buffer: BudgetVec<u8>,
    pub(super) bytes: Option<Bytes>,
    stage: FragmentStage,
    piece: usize,
    span_start: usize,
    copied: usize,
    covered: usize,
    pub(super) origins: usize,
    /// The reader's other storage, once the reader has audited it.
    pub(super) reader_storage: FragmentStorage,
}

/// Whether the reader has counted the owners retained beside this copy.
#[derive(Clone, Copy)]
#[repr(u8)]
pub(super) enum FragmentStorage {
    Deferred,
    Unaudited,
    Audited(usize),
}

impl FragmentStorage {
    pub(super) fn bytes(self) -> Option<usize> {
        match self {
            Self::Deferred => None,
            Self::Unaudited => Some(0),
            Self::Audited(bytes) => Some(bytes),
        }
    }
}

/// How far the copy of an unfinished tail has come.
#[derive(Clone, Copy)]
enum FragmentStage {
    /// Measuring the tail's coverage and origins; `span` is the span of the current piece, or
    /// `None` before its first.
    Scan { span: Option<usize> },
    /// The buffer is reserved; copying from span `span` of the current piece.
    Copy { span: usize },
}

impl Incomplete {
    pub(super) fn new(kind: FragmentKind, range: Range<u64>, pool: &Budget) -> Self {
        Self {
            kind,
            range,
            buffer: BudgetVec::new(pool),
            bytes: None,
            stage: FragmentStage::Scan { span: None },
            piece: 0,
            span_start: 0,
            copied: 0,
            covered: 0,
            origins: 0,
            reader_storage: FragmentStorage::Deferred,
        }
    }

    #[cfg(test)]
    pub(super) fn scan_complete(&self, pieces: usize) -> bool {
        matches!(self.stage, FragmentStage::Scan { .. }) && self.piece == pieces
    }

    #[cfg(test)]
    pub(super) fn copy_complete(&self, pieces: usize) -> bool {
        matches!(self.stage, FragmentStage::Copy { .. }) && self.piece == pieces
    }

    fn scan(
        &mut self,
        mut span: Option<usize>,
        pieces: &[Piece],
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        while let Some(piece) = pieces.get(self.piece) {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if !work.try_charge(1) {
                self.stage = FragmentStage::Scan { span };
                return Ok(false);
            }
            let pes = piece.source.pes();
            if let Some(index) = span {
                if let Some(payload) = pes.spans().get(index) {
                    let length = payload.as_ref().len();
                    let begin = piece
                        .range
                        .start
                        .checked_add(self.span_start as u64)
                        .ok_or(Error::Overflow)?;
                    let end = begin.checked_add(length as u64).ok_or(Error::Overflow)?;
                    let count = self
                        .range
                        .end
                        .min(end)
                        .saturating_sub(self.range.start.max(begin));
                    self.covered = self
                        .covered
                        .checked_add(usize::try_from(count).map_err(|_| Error::Overflow)?)
                        .ok_or(Error::Overflow)?;
                    self.span_start = self.span_start.checked_add(length).ok_or(Error::Overflow)?;
                    span = Some(index + 1);
                } else {
                    self.piece += 1;
                    span = None;
                    self.span_start = 0;
                }
            } else {
                if piece.range.start < self.range.end && self.range.start < piece.range.end {
                    self.origins += 1;
                }
                span = Some(0);
            }
            self.stage = FragmentStage::Scan { span };
        }
        Ok(true)
    }

    /// Reserves the buffer once the scan is complete; `false` when the work grant is spent.
    fn prepare(
        &mut self,
        span: Option<usize>,
        reader_storage: usize,
        pieces: &[Piece],
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        if !self.scan(span, pieces, work, cancel)? || !work.try_charge(1) {
            return Ok(false);
        }
        let size =
            usize::try_from(self.range.end - self.range.start).map_err(|_| Error::Overflow)?;
        if self.covered != size {
            return Err(Error::Internal("MPEG-TS fragment source extent"));
        }
        // The EOF audit counted all remaining reader owners, without any
        // caller-only reservations. Add the complete publication peak here.
        let publication = self.kind.publication_bytes()?;
        let minimum = self
            .origins
            .checked_mul(size_of::<PayloadSource>())
            .and_then(|n| n.checked_add(reader_storage))
            .and_then(|n| n.checked_add(size))
            .and_then(|n| n.checked_add(Bytes::owner_overhead_bytes()))
            .and_then(|n| n.checked_add(publication))
            .ok_or(Error::Overflow)?;
        let limit = self.buffer.budget().limit();
        if minimum > limit {
            return Err(Error::Limit {
                requested: minimum,
                maximum: limit,
            });
        }
        self.buffer.try_reserve_exact(size)?;
        self.stage = FragmentStage::Copy { span: 0 };
        self.piece = 0;
        self.span_start = 0;
        Ok(true)
    }

    /// Copies the validated tail after the reader's audit of `reader_storage` bytes.
    pub(super) fn copy(
        &mut self,
        reader_storage: usize,
        pieces: &[Piece],
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        if self.bytes.is_some() {
            return Ok(true);
        }
        let mut index = match self.stage {
            FragmentStage::Scan { span } => {
                if !self.prepare(span, reader_storage, pieces, work, cancel)? {
                    return Ok(false);
                }
                0
            }
            FragmentStage::Copy { span } => span,
        };
        while let Some(piece) = pieces.get(self.piece) {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let Some(span) = piece.source.pes().spans().get(index) else {
                if !work.try_charge(1) {
                    return Ok(false);
                }
                self.piece += 1;
                index = 0;
                self.stage = FragmentStage::Copy { span: 0 };
                self.span_start = 0;
                continue;
            };
            let bytes = span.as_ref();
            let begin = piece
                .range
                .start
                .checked_add(self.span_start as u64)
                .ok_or(Error::Overflow)?;
            let end = begin
                .checked_add(bytes.len() as u64)
                .ok_or(Error::Overflow)?;
            let start = self.range.start.max(begin);
            let length = usize::try_from(self.range.end.min(end).saturating_sub(start))
                .map_err(|_| Error::Overflow)?;
            if self.copied == length {
                if !work.try_charge(1) {
                    return Ok(false);
                }
                index += 1;
                self.stage = FragmentStage::Copy { span: index };
                self.span_start = self
                    .span_start
                    .checked_add(bytes.len())
                    .ok_or(Error::Overflow)?;
                self.copied = 0;
                continue;
            }
            let count = usize::try_from(work.take((length - self.copied).min(4096) as u64))
                .map_err(|_| Error::Overflow)?;
            if count == 0 {
                return Ok(false);
            }
            let at = usize::try_from(start - begin).map_err(|_| Error::Overflow)? + self.copied;
            self.buffer.try_extend_from_slice(&bytes[at..at + count])?;
            self.copied += count;
        }
        if !work.try_charge(1) {
            return Ok(false);
        }
        let empty = BudgetVec::new(self.buffer.budget());
        match std::mem::replace(&mut self.buffer, empty).freeze() {
            Ok(bytes) => {
                self.bytes = Some(bytes);
                Ok(true)
            }
            Err(error) => {
                self.buffer = error.value;
                Err(error.error)
            }
        }
    }
}
