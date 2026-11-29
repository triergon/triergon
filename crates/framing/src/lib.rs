#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![warn(
    missing_docs,
    missing_debug_implementations,
    unreachable_pub,
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::unwrap_used,
    clippy::expect_used
)]

pub mod aac;
pub mod ac3;
pub mod av1;
pub mod avc;
pub mod compat;
pub mod dts;
pub mod flac;
pub mod hevc;
pub mod mpeg_audio;
pub mod nal;
pub mod opus;
pub mod picture_output;
#[cfg(feature = "reference-trace")]
pub mod reference_trace;
pub mod vorbis;
pub mod vp9;

mod canonical;
mod inline_storage;
mod record_input;

use triergon_core::{
    Budget, BudgetVec, Bytes, Error, InputCursor, InputRequest, InputToken, InputWindow, Result,
    SourceFailure, SourceId, WorkBudget,
};

/// Whether a job may be stepped again after `error`: the pool refused storage it
/// can grant once the caller frees some.
#[inline]
pub(crate) const fn retryable(error: Error) -> bool {
    matches!(error, Error::Backpressure { .. } | Error::Allocation)
}

/// [`Error::Limit`] when `requested` exceeds `maximum`.
#[inline]
pub(crate) fn check_limit(requested: usize, maximum: usize) -> Result<()> {
    if requested > maximum {
        Err(Error::Limit { requested, maximum })
    } else {
        Ok(())
    }
}

/// A named count bound, distinguished from a byte capacity.
#[inline]
pub(crate) fn check_count(requested: usize, maximum: usize, name: &'static str) -> Result<()> {
    if requested > maximum {
        Err(Error::Policy(name))
    } else {
        Ok(())
    }
}

/// Freezes `output`, leaving an empty vector on its pool; a refused freeze leaves the
/// charged bytes in `output` for retry.
pub(crate) fn freeze_whole(output: &mut BudgetVec<u8>) -> Result<Bytes> {
    let empty = BudgetVec::new(output.budget());
    match std::mem::replace(output, empty).freeze() {
        Ok(bytes) => Ok(bytes),
        Err(refused) => {
            *output = refused.value;
            Err(refused.error)
        }
    }
}

/// The output a reader is building in `slot`; the first use after a freeze starts an
/// empty one on `pool`.
// An empty vector without a pool adds a drop-time null test and measured +0.85% on transport.
#[inline(always)]
pub(crate) fn started<'a>(
    slot: &'a mut Option<BudgetVec<u8>>,
    pool: &Budget,
) -> &'a mut BudgetVec<u8> {
    slot.get_or_insert_with(|| BudgetVec::new(pool))
}

/// Freezes the output in `slot`, leaving none; a refused freeze puts it back for retry.
#[inline(always)]
pub(crate) fn freeze_started(slot: &mut Option<BudgetVec<u8>>, pool: &Budget) -> Result<Bytes> {
    match slot.take().unwrap_or_else(|| BudgetVec::new(pool)).freeze() {
        Ok(bytes) => Ok(bytes),
        Err(refused) => {
            *slot = Some(refused.value);
            Err(refused.error)
        }
    }
}

/// A reader's input: an [`InputCursor`] until the reader fails, then the request it
/// had open and the error it returns from then on.
#[derive(Debug)]
pub(crate) enum ReaderInput {
    Open(InputCursor),
    Failed { request: InputRequest, error: Error },
}

impl ReaderInput {
    /// The open request; once failed, the request that was open then.
    pub(crate) fn request(&self) -> InputRequest {
        match self {
            Self::Open(cursor) => cursor.request(),
            Self::Failed { request, .. } => request.clone(),
        }
    }
    /// Source offset of the next byte the cursor yields.
    pub(crate) fn position(&self) -> u64 {
        match self {
            Self::Open(cursor) => cursor.position(),
            Self::Failed { request, .. } => request.offset,
        }
    }
    /// Generation of the cursor's token.
    pub(crate) fn generation(&self) -> u64 {
        match self {
            Self::Open(cursor) => cursor.generation(),
            Self::Failed { request, .. } => request.token.generation(),
        }
    }
    pub(crate) fn source(&self) -> SourceId {
        match self {
            Self::Open(cursor) => cursor.source(),
            Self::Failed { request, .. } => request.source,
        }
    }
    /// The error that ended the reader, if any.
    pub(crate) fn failure(&self) -> Option<Error> {
        match self {
            Self::Open(_) => None,
            Self::Failed { error, .. } => Some(*error),
        }
    }
    /// The cursor, or the error that ended the reader.
    pub(crate) fn cursor(&mut self) -> Result<&mut InputCursor> {
        match self {
            Self::Open(cursor) => Ok(cursor),
            Self::Failed { error, .. } => Err(*error),
        }
    }
    /// The token of the open request; once failed, of the request that was open then.
    pub(crate) fn token(&self) -> InputToken {
        match self {
            Self::Open(cursor) => cursor.token(),
            Self::Failed { request, .. } => request.token,
        }
    }
    pub(crate) fn provide(&mut self, window: &InputWindow) -> Result<()> {
        self.cursor()?.provide(window)
    }

    pub(crate) fn provide_owned(&mut self, window: InputWindow) -> Result<()> {
        self.cursor()?.provide_owned(window)
    }

    pub(crate) fn finish(
        &mut self,
        source: SourceId,
        token: InputToken,
        buffer: &mut BudgetVec<u8>,
    ) -> Result<()> {
        let result = self.cursor()?.finish(source, token);
        if matches!(result, Err(Error::Truncated)) {
            self.stop(Error::Truncated, buffer);
        }
        result
    }

    pub(crate) fn fail(
        &mut self,
        source: SourceId,
        token: InputToken,
        failure: SourceFailure,
        buffer: &mut BudgetVec<u8>,
    ) -> Result<()> {
        self.cursor()?.fail(source, token, failure)?;
        self.stop(failure.into(), buffer);
        Ok(())
    }

    pub(crate) fn stop(&mut self, error: Error, buffer: &mut BudgetVec<u8>) {
        self.cancel_and_fail_with(error);
        *buffer = BudgetVec::new(buffer.budget());
    }

    /// Ends the input with `error`, keeping the request that is open.
    pub(crate) fn fail_with(&mut self, error: Error) {
        let request = self.request();
        *self = Self::Failed { request, error };
    }
    /// [`fail_with`](Self::fail_with), failing the cursor with
    /// [`SourceFailure::Cancelled`] first when `error` is [`Error::Cancelled`].
    pub(crate) fn cancel_and_fail_with(&mut self, error: Error) {
        if let (Error::Cancelled, Self::Open(cursor)) = (error, &mut *self) {
            let _ = cursor.fail(cursor.source(), cursor.token(), SourceFailure::Cancelled);
        }
        self.fail_with(error);
    }
}

/// One step of a work-bounded job that requests no input.
///
/// `Ready` occurs exactly once; later calls return `Complete` unless the job was
/// cancelled or failed.
#[derive(Debug)]
pub enum BuildStep<T> {
    /// The work budget is spent; call again with more.
    Yield,
    /// The job's output.
    Ready(T),
    /// The output was already returned.
    Complete,
}

/// Drives a framing job to its next output, supplying 1,048,576 work units per
/// poll. Returns `None` on completion and propagates the job's errors.
pub fn run_build<T>(
    mut step: impl FnMut(&mut WorkBudget) -> Result<BuildStep<T>>,
) -> Result<Option<T>> {
    loop {
        match step(&mut WorkBudget::new(1 << 20))? {
            BuildStep::Yield => {}
            BuildStep::Ready(value) => return Ok(Some(value)),
            BuildStep::Complete => return Ok(None),
        }
    }
}

/// Progress of a job that publishes its output into a caller-provided slot
/// (`step_into` of the AVC and HEVC record parsers and of [`compat::nal::NalPacketJob`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotProgress {
    /// The work budget is spent and the slot stays empty; call again with more.
    Yield,
    /// The output was placed in the previously empty slot.
    Ready,
    /// The output was already published; the slot stays empty.
    Complete,
}

// Typed output traits cost +0.36% on AVC packet framing, and direct BuildStep added 7,760 instructions on empty HEVC configuration.
impl SlotProgress {
    /// The [`BuildStep`] of a job that published into `ready`: the value the slot
    /// received, or the progress without one.
    pub(crate) fn into_build_step<T>(self, ready: Option<T>) -> BuildStep<T> {
        match ready {
            Some(value) => BuildStep::Ready(value),
            None if self == Self::Complete => BuildStep::Complete,
            None => BuildStep::Yield,
        }
    }
}
