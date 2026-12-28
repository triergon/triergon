//! The proof that bytes joined across packets hold no Annex B start code, shared by the
//! unframed runs of [`annex_b`](super::annex_b) and [`opaque_video`](super::opaque_video).
use super::check_cancel;
use super::pes::DemuxSpan;
use std::sync::atomic::AtomicBool;
use triergon_core::{Error, Result, WorkBudget};

/// What the bytes read so far say about the run.
#[derive(Debug, Default)]
pub(super) struct UnframedRun {
    /// Zero bytes at the end of the run, counted to two.
    zeros: u8,
    /// Zero bytes before the first other byte.
    pub(super) leading_zeros: usize,
    /// Whether the run has a byte other than zero.
    pub(super) nonzero: bool,
}

impl UnframedRun {
    /// Reads the next bytes of the run, or returns `false` where they complete a start code.
    fn read(&mut self, bytes: &[u8]) -> bool {
        for &byte in bytes {
            if byte == 1 && self.zeros == 2 {
                return false;
            }
            self.zeros = if byte == 0 {
                (self.zeros + 1).min(2)
            } else {
                0
            };
        }
        if !self.nonzero {
            let leading = bytes.iter().take_while(|&&byte| byte == 0).count();
            self.leading_zeros += leading;
            self.nonzero = leading < bytes.len();
        }
        true
    }
}

/// A resumable read of one packet's payload spans into an [`UnframedRun`].
#[derive(Debug, Default)]
pub(super) struct SpanScan {
    span: usize,
    offset: usize,
    seen: usize,
}

impl SpanScan {
    /// Reads `spans` within `work` and returns their length once all are read, or `None` when
    /// the grant is spent.
    ///
    /// Fails with `found` at a start code, and with `Cancelled` when `cancel` is set.
    pub(super) fn poll(
        &mut self,
        spans: &[DemuxSpan],
        run: &mut UnframedRun,
        found: Error,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<usize>> {
        while let Some(span) = spans.get(self.span) {
            check_cancel(cancel)?;
            let rest = &span.as_ref()[self.offset..];
            if rest.is_empty() {
                if !work.try_charge(1) {
                    return Ok(None);
                }
                self.span += 1;
                self.offset = 0;
                continue;
            }
            // At most one page between two cancellation checks.
            let count = work.take(rest.len().min(4096) as u64) as usize;
            if count == 0 {
                return Ok(None);
            }
            if !run.read(&rest[..count]) {
                return Err(found);
            }
            self.offset += count;
            self.seen = self.seen.checked_add(count).ok_or(Error::Overflow)?;
        }
        Ok(Some(self.seen))
    }
}

#[cfg(test)]
mod tests {
    use super::UnframedRun;

    #[test]
    fn a_start_code_is_found_across_reads() {
        for split in 0..=4 {
            let bytes = [0, 0, 0, 1];
            let mut run = UnframedRun::default();
            assert!(!(run.read(&bytes[..split]) && run.read(&bytes[split..])));
        }
    }

    #[test]
    fn leading_zeros_stop_at_the_first_other_byte() {
        let mut run = UnframedRun::default();
        assert!(run.read(&[0, 0, 0]));
        assert!(!run.nonzero);
        assert!(run.read(&[0, 2, 0, 0]));
        assert!(run.read(&[3, 0]));
        assert!(run.nonzero);
        assert_eq!(run.leading_zeros, 4);
    }
}
