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
        let result = self.input.cursor()?.finish(source, token);
        if result == Err(Error::Truncated) {
            self.stop(Error::Truncated);
        }
        result
    }

    pub(super) fn fail(
        &mut self,
        source: SourceId,
        token: InputToken,
        failure: SourceFailure,
    ) -> Result<()> {
        self.input.cursor()?.fail(source, token, failure)?;
        self.stop(match failure {
            SourceFailure::Transport => Error::Transport,
            SourceFailure::Cancelled => Error::Cancelled,
        });
        Ok(())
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
        self.input.fail_with(error);
        self.stage = S::default();
    }
}
