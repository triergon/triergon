//! The rows of one run of a view.

use std::fmt::Display;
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

    /// Report the library refusal `error` as a row of kind 8 with `words`, which is all
    /// that a reference can report of its own; the row leaves the [`Self::reason`] out.
    ///
    /// # Errors
    ///
    /// When the trace cannot be written.
    pub fn refusal(&mut self, words: &[u64], error: impl Display) -> Result {
        self.reason(error);
        self.row(8, words)
    }

    /// Name in trace mode, on stderr, the library error that no row holds.
    pub fn reason(&self, error: impl Display) {
        if self.tracing() {
            eprintln!("{error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The totals and the trace of the rows `report` writes.
    fn traced(report: impl FnOnce(&mut Rows<'_>) -> Result) -> (Outcome, String) {
        let (mut outcome, mut trace) = (Outcome::default(), Vec::new());
        report(&mut Rows::new(&mut outcome, Some(&mut trace))).unwrap();
        (outcome, String::from_utf8(trace).unwrap())
    }

    #[test]
    fn words_extend_the_sign_of_signed_values() {
        assert_eq!(words![-1_i8, true, 7_usize], [u64::MAX, 1, 7]);
    }

    #[test]
    fn a_custom_line_changes_the_trace_but_not_the_fold() {
        let fields = words![-2_i64, 5];
        let (plain, line) = traced(|rows| rows.row_with(3, &fields, b"\x0f"));
        assert_eq!(line, "3 18446744073709551614 5 0f\n");
        let (custom, line) = traced(|rows| rows.row_as(3, &fields, b"\x0f", || "-2 5".into()));
        assert_eq!(line, "-2 5\n");
        assert_eq!(plain.digest, custom.digest);
        assert_eq!((plain.packets, plain.bytes), (custom.packets, custom.bytes));
    }

    #[test]
    fn a_refusal_is_a_row_without_its_reason() {
        let (refused, line) = traced(|rows| rows.refusal(&[], "no"));
        assert_eq!(line, "8\n");
        assert_eq!((refused.packets, refused.bytes, refused.digest), (1, 0, 8));
        let (_, line) = traced(|rows| rows.refusal(&[9], "no"));
        assert_eq!(line, "8 9\n");
    }

    #[test]
    fn a_fold_reports_no_packet() {
        let (outcome, line) = traced(|rows| {
            rows.fold(&[1, 2]);
            Ok(())
        });
        assert_eq!((outcome.packets, outcome.bytes, line.as_str()), (0, 0, ""));
        assert_ne!(outcome.digest, Outcome::default().digest);
    }
}
