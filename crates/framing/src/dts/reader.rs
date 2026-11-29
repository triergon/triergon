//! Cursor failures and frame disposal shared by the DTS stream readers.
use crate::{ReaderInput, retryable};
use triergon_core::{Error, InputCursor, InputToken, Result, SourceFailure, SourceId};

pub(super) struct ReaderState<S> {
    pub(super) input: ReaderInput,
    pub(super) stage: S,
}

impl<S: Default> ReaderState<S> {
    pub(super) fn new(cursor: InputCursor) -> Self {
        Self {
            input: ReaderInput::Open(cursor),
            stage: S::default(),
        }
    }

    pub(super) fn healthy(&self) -> Result<()> {
        self.input.failure().map_or(Ok(()), Err)
    }

    pub(super) fn finish(&mut self, source: SourceId, token: InputToken) -> Result<()> {
        self.input
            .finish(source, token, || self.stage = S::default())
    }

    pub(super) fn fail(
        &mut self,
        source: SourceId,
        token: InputToken,
        failure: SourceFailure,
    ) -> Result<()> {
        self.input
            .fail(source, token, failure, || self.stage = S::default())
    }

    pub(super) fn keep_error<T>(&mut self, result: Result<T>) -> Result<T> {
        if let Err(error) = result
            && !retryable(error)
        {
            self.stop(error);
        }
        result
    }

    fn stop(&mut self, error: Error) {
        self.input.stop(error, || self.stage = S::default());
    }
}
