//! The block boundaries of the WebVTT demuxer.
//!
//! CR and LF are skipped between blocks. Inside a block, a run that
//! leaves it open is retained. A NUL ends the current block
//! and is consumed. A NUL between blocks ends the document.

use super::is_break;
use super::lines::Span;
use triergon_core::WorkBudget;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Block {
    /// The bytes of one block, as a range of the document.
    Text(Span),
    /// The document has no more blocks; every later call returns this too.
    End,
}

#[derive(Debug)]
pub(super) struct Blocks {
    /// Next byte to scan.
    cursor: usize,
    /// Start of the block being cut; `None` between blocks.
    start: Option<usize>,
    /// Whether the last run of line-break bytes in the block ended with CR.
    after_cr: bool,
    repeating: bool,
    /// The remaining bytes of a line-break run already classified.
    remaining_run: u8,
}

const CR: u8 = b'\r';

/// The run of line-break bytes starting at `source[at]`, as its length if
/// the run leaves the block open, or `None` when it ends the block.
fn open_run(source: &[u8], at: usize, after_cr: bool) -> Option<usize> {
    // Every run that leaves a block open is at most three bytes long.
    let window = &source[at..source.len().min(at + 4)];
    let length = window.iter().take_while(|&&byte| is_break(byte)).count();
    match &window[..length] {
        b"\n" | b"\n\r" | b"\r" => Some(length),
        b"\r\r" | b"\r\n" | b"\r\n\r" if !after_cr => Some(length),
        _ => None,
    }
}

impl Blocks {
    pub(super) fn new() -> Self {
        Self {
            cursor: 0,
            start: None,
            after_cr: false,
            repeating: false,
            remaining_run: 0,
        }
    }

    /// Offers the completed block again if its cue could not be stored.
    #[cold]
    #[inline(never)]
    pub(super) fn repeat(&mut self, span: Span) {
        self.cursor = span.end;
        self.start = Some(span.start);
        self.repeating = true;
    }

    /// The next block, or `None` when `work` runs out first. Each byte scanned
    /// costs one unit.
    pub(super) fn next(&mut self, source: &[u8], work: &mut WorkBudget) -> Option<Block> {
        if self.remaining_run != 0 {
            let paid = work.take(u64::from(self.remaining_run)) as u8;
            self.cursor += usize::from(paid);
            self.remaining_run -= paid;
            if self.remaining_run != 0 {
                return None;
            }
        }
        loop {
            if self.repeating {
                self.repeating = false;
                let end = self.cursor;
                self.cursor += usize::from(source.get(end) == Some(&0));
                return self
                    .start
                    .take()
                    .map(|start| Block::Text(Span { start, end }));
            }
            let Some(start) = self.start else {
                // Between blocks: skip line breaks.
                let byte = source.get(self.cursor).copied().unwrap_or(0);
                if byte == 0 {
                    return Some(Block::End);
                }
                if is_break(byte) {
                    if !work.try_charge(1) {
                        return None;
                    }
                    self.cursor += 1;
                } else {
                    self.start = Some(self.cursor);
                    self.after_cr = false;
                }
                continue;
            };
            let rest = &source[self.cursor..];
            if rest.is_empty() {
                self.start = None;
                return Some(Block::Text(Span {
                    start,
                    end: source.len(),
                }));
            }
            let budget = usize::try_from(work.remaining()).unwrap_or(usize::MAX);
            let window = &rest[..rest.len().min(budget)];
            if window.is_empty() {
                return None;
            }
            let Some(offset) = window.iter().position(|&byte| byte == 0 || is_break(byte)) else {
                work.take(window.len() as u64);
                self.cursor += window.len();
                continue;
            };
            work.take(offset as u64);
            let at = self.cursor + offset;
            if source[at] == 0 {
                work.take(1);
                self.cursor = at + 1;
                self.start = None;
                return Some(Block::Text(Span { start, end: at }));
            }
            let Some(length) = open_run(source, at, self.after_cr) else {
                // The run is skipped, and paid for, before the next block.
                self.cursor = at;
                self.start = None;
                return Some(Block::Text(Span { start, end: at }));
            };
            self.after_cr = source[at + length - 1] == CR;
            let paid = work.take(length as u64) as usize;
            self.cursor = at + paid;
            if paid < length {
                self.remaining_run = (length - paid) as u8;
                return None;
            }
        }
    }
}
