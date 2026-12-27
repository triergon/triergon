//! Synchronisation: finding a header that the frames after it confirm.
use super::{Format, Next, Phase, Reader, Then};
use crate::input::{Flow, Wait};
use crate::syntax::{Length, Probe};
use crate::tags::{TRAILING_DECIDE, Trailing, trailing};
use std::sync::atomic::AtomicBool;
use triergon_core::{Error, Result, WorkBudget};

/// Bytes a sync scan examines before it drops what it has passed.
const SCAN_CHUNK: usize = 4096;

#[derive(Clone, Copy)]
pub(super) enum SyncSearch {
    Opening { scanned: u64 },
    AfterFrame { end: usize },
}

pub(super) enum SyncResult<H> {
    Header(H),
    DropPrefix,
    End,
}

/// One stretch of a sync search, as far as the step's work allows.
pub(super) enum Scan {
    /// A sync byte at this offset.
    Found(usize),
    /// No sync byte before this offset.
    Passed(usize),
    /// No work left.
    Spent,
}

/// Look for `sync` in `view` from `from`, charging one work unit per byte examined.
// Calling this scan out of line costs 1.6% on multichannel FLAC.
pub(super) fn scan(view: &[u8], from: usize, sync: u8, work: &mut WorkBudget) -> Scan {
    let Some(rest) = view.get(from..).filter(|rest| !rest.is_empty()) else {
        return Scan::Passed(from.max(view.len()));
    };
    let budget = usize::try_from(work.remaining()).unwrap_or(usize::MAX);
    if budget == 0 {
        return Scan::Spent;
    }
    let rest = &rest[..rest.len().min(budget)];
    if let Some(offset) = find(rest, sync) {
        work.take(offset as u64 + 1);
        Scan::Found(from + offset)
    } else {
        work.take(rest.len() as u64);
        Scan::Passed(from + rest.len())
    }
}

/// The first `byte` in `hay`, sixteen bytes at a time: frame payloads are long and sync
/// bytes rare. Two words per round share one test, which keeps the scan short where
/// it is inlined into the reader's step and has few registers to spare.
// Calling the search out of line costs 2.2% on multichannel FLAC.
#[inline]
fn find(hay: &[u8], byte: u8) -> Option<usize> {
    const LOW: u64 = 0x0101_0101_0101_0101;
    const HIGH: u64 = 0x8080_8080_8080_8080;
    let pattern = LOW * u64::from(byte);
    // The high bit of each byte of `word` equal to `byte`. A borrow can also mark a
    // byte above a true match, never below one, so the lowest mark is exact.
    let marks = |word: &[u8]| {
        let word = u64::from_le_bytes(word.try_into().unwrap_or([0; 8])) ^ pattern;
        word.wrapping_sub(LOW) & !word & HIGH
    };
    let mut pairs = hay.chunks_exact(16);
    for (index, pair) in pairs.by_ref().enumerate() {
        let (first, second) = pair.split_at(8);
        let (first, second) = (marks(first), marks(second));
        if first | second != 0 {
            let bit = if first != 0 {
                first.trailing_zeros()
            } else {
                64 + second.trailing_zeros()
            };
            return Some(index * 16 + bit as usize / 8);
        }
    }
    let tail = hay.len() - pairs.remainder().len();
    pairs
        .remainder()
        .iter()
        .position(|&b| b == byte)
        .map(|at| tail + at)
}

impl<F: Format> Reader<F> {
    /// Whether a sync candidate at `at` is followed by `depth` frames of the same
    /// stream, or by the end of the audio. `Err(len)` asks for a view of `len` bytes.
    fn chain(
        &self,
        view: &[u8],
        at: usize,
        header: F::Header,
        depth: u8,
        at_end: bool,
    ) -> std::result::Result<bool, usize> {
        if depth == 0 {
            return Ok(true);
        }
        let next = match self.format.length(&header) {
            Length::Known(len) => at + len,
            Length::Search { minimum } => {
                match self.confirmed_end(view, at, header, minimum, at_end)? {
                    Some(next) => next,
                    None => return Ok(false),
                }
            }
        };
        if next > view.len() {
            return if at_end {
                Ok(false)
            } else {
                Err(next + F::PROBE)
            };
        }
        let rest = &view[next..];
        if rest.is_empty() && at_end {
            return Ok(true);
        }
        match trailing(rest, self.remaining_after(next), at_end) {
            Trailing::Tag(_) => return Ok(true),
            Trailing::Undecided => return Err(next + TRAILING_DECIDE),
            Trailing::No => {}
        }
        match self.format.probe(rest) {
            Probe::Header(following)
                if self.format.continues(&header, &following)
                    || self.format.joins(&header, &following)
                    || (F::SEQUENCE_CLOCK_HZ != 0 && at == 0 && depth == 1) =>
            {
                self.chain(view, next, following, depth - 1, at_end)
            }
            Probe::Short if !at_end => Err(next + F::PROBE),
            _ => Ok(false),
        }
    }

    /// The end of a frame at `at` that its own check confirms, `None` when there is none
    /// within the frame limit. Used to trust a sync candidate, so damaged frames fail.
    fn confirmed_end(
        &self,
        view: &[u8],
        at: usize,
        header: F::Header,
        minimum: usize,
        at_end: bool,
    ) -> std::result::Result<Option<usize>, usize> {
        let limit = at.saturating_add(self.limits.frame_bytes);
        let stop = view.len().min(limit);
        let mut p = at + minimum.max(1);
        while p < stop {
            let Some(offset) = view[p..stop].iter().position(|&b| b == F::SYNC) else {
                break;
            };
            p += offset;
            match self.format.probe(&view[p..]) {
                Probe::Header(next)
                    if self.format.continues(&header, &next)
                        && self.format.checks(&view[at..p]) =>
                {
                    return Ok(Some(p));
                }
                Probe::Short if !at_end => return Err(p + F::PROBE),
                _ => p += 1,
            }
        }
        if view.len() >= limit {
            return Ok(None);
        }
        if at_end {
            let confirmed = self.format.checks(&view[at..]);
            return Ok(confirmed.then_some(view.len()));
        }
        Err((view.len() * 2)
            .max(view.len() + SCAN_CHUNK)
            .min(limit.saturating_add(F::PROBE)))
    }

    pub(super) fn sync(
        &mut self,
        mut at: usize,
        scanned: u64,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Next> {
        let outcome = self.scan_headers(&mut at, SyncSearch::Opening { scanned }, work, cancel)?;
        let then = match outcome {
            Flow::Wait(wait) => {
                self.phase = Phase::Sync { at, scanned };
                return Ok(Flow::Wait(wait));
            }
            Flow::Ready(SyncResult::End) => return self.sync_exhausted(),
            Flow::Ready(SyncResult::DropPrefix) => Then::Sync {
                scanned: scanned + at as u64,
            },
            Flow::Ready(SyncResult::Header(header)) => {
                if let Some(seeking) = self.seeking.as_mut() {
                    seeking.scanned += scanned + at as u64;
                }
                Then::Found(header)
            }
        };
        self.phase = if at == 0 {
            Self::resume(then)
        } else {
            Phase::Discard {
                left: at as u64,
                then,
            }
        };
        Ok(Flow::Ready(None))
    }

    /// Search for a confirmed header without consuming the input in the view.
    // One copy serves the opening and the recovery search, which intact frames skip.
    #[inline(never)]
    pub(super) fn scan_headers(
        &mut self,
        at: &mut usize,
        search: SyncSearch,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Flow<SyncResult<F::Header>>> {
        let (depth, limit, first, refusal) = match search {
            SyncSearch::Opening { scanned } => (
                F::CONFIRM,
                self.limits.sync_scan_bytes.saturating_sub(scanned),
                0,
                "no frame sync within the scan limit",
            ),
            SyncSearch::AfterFrame { end } => (
                1,
                self.limits.sync_scan_bytes,
                end,
                "frame sync lost beyond the scan limit",
            ),
        };
        let last = first.saturating_add(usize::try_from(limit).unwrap_or(usize::MAX));
        let stop = last.saturating_add(1);
        loop {
            if *at > last {
                return Err(Error::Policy(refusal));
            }
            if matches!(search, SyncSearch::Opening { .. }) && *at >= SCAN_CHUNK {
                return Ok(Flow::Ready(SyncResult::DropPrefix));
            }
            if let Flow::Wait(wait) = self.need(*at + F::PROBE, work, cancel)? {
                return Ok(Flow::Wait(wait));
            }
            let at_end = self.input.ended();
            let view = self.input.view();
            let candidate = match scan(&view[..view.len().min(stop)], *at, F::SYNC, work) {
                Scan::Found(candidate) => candidate,
                Scan::Passed(next) if next < view.len() || !at_end => {
                    *at = next;
                    continue;
                }
                Scan::Passed(_) => return Ok(Flow::Ready(SyncResult::End)),
                Scan::Spent => return Ok(Flow::Wait(Wait::Yield)),
            };
            *at = candidate;
            let header = match self.format.probe(&view[candidate..]) {
                Probe::Header(header) if F::SEQUENCE_CLOCK_HZ != 0 || self.continues(&header) => {
                    header
                }
                Probe::Short if !at_end => {
                    if let Flow::Wait(wait) = self.need(candidate + F::PROBE, work, cancel)? {
                        return Ok(Flow::Wait(wait));
                    }
                    continue;
                }
                _ => {
                    *at += 1;
                    continue;
                }
            };
            match self.chain(view, candidate, header, depth, at_end) {
                Ok(true) => return Ok(Flow::Ready(SyncResult::Header(header))),
                Ok(false) => *at += 1,
                Err(len) => {
                    if let Flow::Wait(wait) = self.need(len, work, cancel)? {
                        return Ok(Flow::Wait(wait));
                    }
                }
            }
        }
    }

    /// The source ended without a sync.
    fn sync_exhausted(&mut self) -> Result<Next> {
        if let Some(seeking) = self.seeking {
            return self.seek_exhausted(seeking);
        }
        if self.opened.is_none() {
            return Err(Error::Invalid("no frame in the source"));
        }
        Ok(Flow::Wait(Wait::End))
    }
}

#[cfg(test)]
mod tests {
    use super::find;

    #[test]
    fn find_agrees_with_a_byte_search_at_every_offset_and_length() {
        // Bytes just below and above the sync byte probe the borrow between lanes.
        for byte in [0x00u8, 0x0b, 0x7f, 0x80, 0xfe, 0xff] {
            let mut hay: Vec<u8> = (0..70u8).map(|i| byte.wrapping_add(i % 3 + 1)).collect();
            hay[20] = byte.wrapping_sub(1);
            for at in 0..hay.len() {
                let mut with = hay.clone();
                with[at] = byte;
                for len in 0..=with.len() {
                    let expected = with[..len].iter().position(|&b| b == byte);
                    assert_eq!(find(&with[..len], byte), expected, "{byte} at {at}, {len}");
                }
            }
            assert_eq!(find(&hay, byte), hay.iter().position(|&b| b == byte));
        }
    }
}
