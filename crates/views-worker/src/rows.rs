//! The rows of one run of a view.

use std::fmt::Debug;
use std::io::Write;

use triergon_harness_protocol::digest::fold;
use triergon_harness_runner::Outcome;

use crate::Result;

/// A value that a row folds and prints as one 64-bit word.
pub trait Word {
    /// The value, sign-extended when it is signed.
    fn word(self) -> u64;
}

macro_rules! words_of {
    ($($integer:ty)*) => {$(
        impl Word for $integer {
            #[inline]
            fn word(self) -> u64 {
                self as u64
            }
        }
    )*};
}
words_of!(bool u8 u16 u32 u64 usize i8 i32 i64);

/// The words of a row: `words![pid, flag, offset]`.
#[macro_export]
macro_rules! words {
    ($($value:expr),* $(,)?) => {
        [$($crate::Word::word($value)),*]
    };
}

/// Where one run of a view reports: the totals that fold its rows and, in trace mode,
/// the writer that prints them.
pub struct Rows<'r> {
    /// The totals of the run.
    pub outcome: &'r mut Outcome,
    trace: Option<&'r mut dyn Write>,
}

impl<'r> Rows<'r> {
    pub(crate) fn new<'w: 'r>(
        outcome: &'r mut Outcome,
        trace: Option<&'r mut (dyn Write + 'w)>,
    ) -> Self {
        let trace = trace.map(|out| out as &mut dyn Write);
        Self { outcome, trace }
    }

    /// Whether the run prints its rows.
    pub fn tracing(&self) -> bool {
        self.trace.is_some()
    }

    /// Report a row without a payload.
    ///
    /// # Errors
    ///
    /// When the trace cannot be written.
    #[inline]
    pub fn row(&mut self, kind: u64, words: &[u64]) -> Result {
        self.row_with(kind, words, &[])
    }

    /// Report a row and the payload it describes, which a trace prints in hexadecimal.
    ///
    /// # Errors
    ///
    /// When the trace cannot be written.
    #[inline]
    pub fn row_with(&mut self, kind: u64, words: &[u64], payload: &[u8]) -> Result {
        Ok(self
            .outcome
            .record_trace(&mut self.trace, kind, words, payload)?)
    }

    /// Fold a row as [`Self::row_with`] does, but print `line`.
    ///
    /// # Errors
    ///
    /// When the trace cannot be written.
    pub fn row_as(
        &mut self,
        kind: u64,
        words: &[u64],
        payload: &[u8],
        line: impl FnOnce() -> String,
    ) -> Result {
        self.outcome.record(kind, words, payload);
        self.print(line)
    }

    /// Fold `words` without counting a packet.
    pub fn fold(&mut self, words: &[u64]) {
        for &word in words {
            fold(&mut self.outcome.digest, word);
        }
    }

    /// Print `line` in trace mode.
    ///
    /// # Errors
    ///
    /// When the trace cannot be written.
    pub fn print(&mut self, line: impl FnOnce() -> String) -> Result {
        if let Some(out) = &mut self.trace {
            writeln!(out, "{}", line())?;
        }
        Ok(())
    }

    /// Report the library refusal `error` as a row of kind 8: `words`, then the error's
    /// `Debug` form, which trace mode also shows on stderr.
    ///
    /// # Errors
    ///
    /// When the trace cannot be written.
    pub fn refusal(&mut self, words: &[u64], error: impl Debug) -> Result {
        let detail = format!("{error:?}");
        if self.tracing() {
            eprintln!("{detail}");
        }
        self.row_with(8, words, detail.as_bytes())
    }
}
