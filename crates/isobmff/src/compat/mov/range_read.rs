//! The read of one byte range that the PCM and physical payload readers share.
use std::{ops::Range, sync::atomic::AtomicBool};
use triergon_core::{
    Budget, BudgetVec, Bytes, Error, InputCursor, InputToken, Result, SourceId, Step, WorkBudget,
};

/// Copies one byte range of a random-access input into a buffer charged to the input's
/// pool. The pool, source, generation, request and position are checked before every
/// read and before the result.
#[derive(Debug)]
pub(super) struct RangeReader {
    source: SourceId,
    token: InputToken,
    position: u64,
    length: usize,
    /// `None` once the bytes are delivered or the read has failed.
    buffer: Option<BudgetVec<u8>>,
    freeze_paid: bool,
    failed: Option<Error>,
    texts: RangeReadTexts,
}
/// What a [`RangeReader`] reports as `Error::Invalid`.
#[derive(Clone, Copy, Debug)]
pub(super) struct RangeReadTexts {
    /// Something else moved the input.
    pub(super) moved: &'static str,
    /// The bytes were delivered before.
    pub(super) finished: &'static str,
}
impl RangeReader {
    /// Reserves the buffer, then requests the first byte of `range`.
    pub(super) fn new(
        input: &mut InputCursor,
        range: &Range<u64>,
        texts: RangeReadTexts,
    ) -> Result<Self> {
        let length = length(range)?;
        let mut buffer = BudgetVec::new(input.budget());
        buffer.try_reserve_exact(length)?;
        input.request_range(range.start)?;
        Ok(Self {
            source: input.source(),
            token: input.token(),
            position: range.start,
            length,
            buffer: Some(buffer),
            freeze_paid: false,
            failed: None,
            texts,
        })
    }
    /// The input token of the read.
    pub(super) fn token(&self) -> InputToken {
        self.token
    }
    /// Reads toward the end of the range, then returns what `finish` makes of its bytes.
    /// `Error::Truncated` when the source ends first. A failure other than backpressure is
    /// sticky and releases the buffer. `pool` is the one the range was planned in.
    pub(super) fn poll<T>(
        &mut self,
        input: &mut InputCursor,
        pool: &Budget,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        finish: impl FnOnce(Bytes) -> T,
    ) -> Result<Step<T>> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        let result = self.read(input, pool, work, cancel, finish);
        if let Err(error) = result
            && !matches!(error, Error::Backpressure { .. })
        {
            self.buffer = None;
            self.failed = Some(error);
        }
        result
    }
    fn read<T>(
        &mut self,
        input: &mut InputCursor,
        pool: &Budget,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
        finish: impl FnOnce(Bytes) -> T,
    ) -> Result<Step<T>> {
        crate::require_bound_input(
            input,
            pool,
            self.source,
            &self.token,
            self.position,
            self.texts.moved,
        )?;
        input.read_into(&mut [], work, cancel)?;
        if work.remaining() == 0 {
            return Ok(Step::Yield);
        }
        let finished = Error::Invalid(self.texts.finished);
        let buffer = self.buffer.as_mut().ok_or(finished)?;
        while buffer.len() < self.length {
            let remaining = self.length - buffer.len();
            match input.read_append(buffer, remaining, work, cancel)? {
                Step::Ready(_) => self.position = input.position(),
                Step::NeedInput(request) => return Ok(Step::NeedInput(request)),
                Step::Yield => return Ok(Step::Yield),
                Step::End(_) => return Err(Error::Truncated),
            }
        }
        if !self.freeze_paid {
            if !work.try_charge(1) {
                return Ok(Step::Yield);
            }
            self.freeze_paid = true;
        }
        let buffer = self.buffer.take().ok_or(finished)?;
        match buffer.freeze() {
            Ok(payload) => Ok(Step::Ready(finish(payload))),
            Err(failure) => {
                self.buffer = Some(failure.value);
                Err(failure.error)
            }
        }
    }
}

/// The length of `range` in memory.
pub(super) fn length(range: &Range<u64>) -> Result<usize> {
    let length = range.end.checked_sub(range.start).ok_or(Error::Overflow)?;
    usize::try_from(length).map_err(|_| Error::Overflow)
}
