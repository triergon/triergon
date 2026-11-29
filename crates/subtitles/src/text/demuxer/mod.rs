//! SubRip and WebVTT documents read as FFmpeg's `srt` and `webvtt` demuxers
//! read them, re-exported as [`crate::compat::document`].
//!
//! A [`Reader`] takes one whole document and publishes its cues in the order
//! the demuxer returns its packets: by start time, ties in document order.
//! Each cue carries the demuxer's millisecond start and duration, its packet
//! bytes and, for WebVTT, the identifier and settings side data. A cue that
//! ends before it starts lasts until the next cue starts, if there is one,
//! and a cue whose start, duration and text equal those of the cue before it
//! is dropped, whatever its identifier and settings. The rules for each
//! syntax are in [`subrip`] and [`webvtt`].

mod blocks;
mod lines;
mod subrip;
mod timestamp;
mod utf16;
mod webvtt;

#[cfg(feature = "reference-trace")]
pub(crate) use timestamp::subrip as subrip_timing;

use blocks::{Block, Blocks};
use lines::{Line, Lines};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{Budget, BudgetVec, Bytes, Error, Result, WorkBudget};

pub(crate) const BYTE_ORDER_MARK: &[u8] = b"\xef\xbb\xbf";

pub(crate) fn is_break(byte: u8) -> bool {
    matches!(byte, b'\r' | b'\n')
}

/// Which demuxer reads the document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Syntax {
    /// FFmpeg's `srt` demuxer.
    SubRip,
    /// FFmpeg's `webvtt` demuxer.
    WebVtt,
}

/// Width used to read decimal timestamp fields before interpreting their low
/// 32 bits as signed values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimestampFieldWidth {
    /// Saturate SubRip fields to signed 32 bits and WebVTT magnitudes to
    /// unsigned 32 bits, as observed on 32-bit ARMv7.
    Bits32,
    /// Use signed and unsigned 64-bit bounds before narrowing, as observed
    /// on AArch64 Linux.
    Bits64,
}

/// Resource bounds of one document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Document bytes, and for a UTF-16 SubRip document its UTF-8
    /// conversion; 16 MiB by default.
    pub max_document_bytes: usize,
    /// Cues read from the document; 65536 by default.
    pub max_cues: usize,
    /// Bytes of SubRip cue text, which the reader assembles from its lines;
    /// 16 MiB by default.
    pub max_text_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_document_bytes: 16 << 20,
            max_cues: 1 << 16,
            max_text_bytes: 16 << 20,
        }
    }
}

/// One packet of the demuxer.
#[derive(Clone, Debug)]
pub struct Cue {
    /// Start in milliseconds.
    pub start_ms: i64,
    /// End minus start in milliseconds; zero and negative values are kept.
    pub duration_ms: i64,
    /// The packet bytes: the cue text, unvalidated.
    pub text: Bytes,
    /// The WebVTT cue identifier, the line before the timing line; `None`
    /// when the cue starts with its timing line, and for SubRip.
    pub identifier: Option<Bytes>,
    /// The WebVTT cue settings; `None` when empty and for SubRip.
    pub settings: Option<Bytes>,
    /// Where the cue was read in the parsed text: the start of its SubRip
    /// timing line, or the end of its WebVTT block.
    #[cfg(feature = "reference-trace")]
    pub(crate) offset: usize,
}

/// What a [`Reader::poll`] produced.
#[derive(Clone, Debug)]
pub enum Status {
    /// The work budget ran out; poll again.
    Yield,
    /// The next cue.
    Ready(Cue),
    /// Every cue has been published.
    End,
}

/// A cue found in the document, with its byte ranges in the reader's text.
#[derive(Clone, Debug)]
struct Entry {
    start_ms: i64,
    duration_ms: i64,
    /// Position in the document, which orders cues with the same start.
    order: u32,
    text: Range<usize>,
    identifier: Option<Range<usize>>,
    settings: Option<Range<usize>>,
    /// [`Cue::offset`].
    #[cfg(feature = "reference-trace")]
    offset: usize,
}

impl Entry {
    /// Whether `next` has this cue's start, duration and text length, so
    /// that it repeats this cue if the text is the same too.
    fn may_repeat(&self, next: &Self) -> bool {
        (self.start_ms, self.duration_ms, self.text.len())
            == (next.start_ms, next.duration_ms, next.text.len())
    }
}

/// The cues read so far, bounded by the limits.
#[derive(Debug)]
struct Entries {
    entries: BudgetVec<Entry>,
    maximum: usize,
}

impl Entries {
    fn push(&mut self, mut entry: Entry) -> Result<()> {
        let count = self.entries.len();
        if count == self.maximum {
            return Err(Error::Limit {
                requested: count + 1,
                maximum: self.maximum,
            });
        }
        entry.order = u32::try_from(count).map_err(|_| Error::Overflow)?;
        self.entries.try_push(entry).map_err(|error| error.error)
    }
}

#[derive(Debug)]
enum Phase {
    /// Converting a UTF-16 SubRip document to UTF-8.
    Decode(utf16::Decoder),
    /// Reading a SubRip document's lines.
    SubRip(Lines, subrip::Parser),
    /// Reading a WebVTT document's blocks.
    WebVtt(Blocks),
    /// Ordering the cues by start time, once `paid` covers its cost.
    Sort {
        paid: u64,
    },
    /// Publishing the cue at `next`, or dropping it as a repeat of the one
    /// before, once `paid` covers its cost.
    Publish {
        next: usize,
        paid: u64,
    },
    Finished,
}

/// Reads one SubRip or WebVTT document into the demuxer's cues.
#[derive(Debug)]
pub struct Reader {
    pool: Budget,
    limits: Limits,
    syntax: Syntax,
    timestamp_width: TimestampFieldWidth,
    /// The parser's source, then the bytes publication's cue ranges point into.
    source: Bytes,
    phase: Phase,
    entries: Entries,
    /// The source before SubRip cue text is assembled.
    #[cfg(feature = "reference-trace")]
    parsed_source: Option<Bytes>,
    /// A converted document's line ends ([`Reader::line_ends`]).
    #[cfg(feature = "reference-trace")]
    line_ends: Option<BudgetVec<(usize, usize)>>,
}

impl Reader {
    /// A reader of `document` that reads out-of-range time fields as FFmpeg
    /// on 32-bit ARMv7 does ([`TimestampFieldWidth::Bits32`]), on every
    /// target. `Error::Limit` when the document is longer than
    /// `limits.max_document_bytes`.
    pub fn new(pool: &Budget, document: Bytes, syntax: Syntax, limits: Limits) -> Result<Self> {
        Self::with_timestamp_field_width(
            pool,
            document,
            syntax,
            limits,
            TimestampFieldWidth::Bits32,
        )
    }

    /// [`new`](Self::new), reading time fields at `timestamp_width`.
    pub fn with_timestamp_field_width(
        pool: &Budget,
        document: Bytes,
        syntax: Syntax,
        limits: Limits,
        timestamp_width: TimestampFieldWidth,
    ) -> Result<Self> {
        crate::bound_bytes(document.len(), limits.max_document_bytes)?;
        let phase = match utf16::Decoder::for_document(pool, &document, syntax, limits) {
            Some(decoder) => Phase::Decode(decoder),
            None => Self::parse_phase(pool, &document, syntax, limits),
        };
        Ok(Self {
            pool: pool.clone(),
            limits,
            syntax,
            timestamp_width,
            source: document,
            phase,
            entries: Entries {
                entries: BudgetVec::new(pool),
                maximum: limits.max_cues,
            },
            #[cfg(feature = "reference-trace")]
            parsed_source: None,
            #[cfg(feature = "reference-trace")]
            line_ends: None,
        })
    }

    /// The text the cues were read from: the document, or its UTF-8
    /// conversion.
    #[cfg(feature = "reference-trace")]
    pub(crate) fn source(&self) -> &Bytes {
        self.parsed_source.as_ref().unwrap_or(&self.source)
    }

    /// For a document converted from UTF-16, the offset after each LF in the
    /// conversion and in the document, in order.
    #[cfg(feature = "reference-trace")]
    pub(crate) fn line_ends(&self) -> Option<&[(usize, usize)]> {
        self.line_ends.as_ref().map(BudgetVec::as_slice)
    }

    fn parse_phase(pool: &Budget, source: &Bytes, syntax: Syntax, limits: Limits) -> Phase {
        match syntax {
            Syntax::SubRip => Phase::SubRip(
                Lines::new(source.as_ref()),
                subrip::Parser::new(pool, limits.max_text_bytes),
            ),
            Syntax::WebVtt => Phase::WebVtt(Blocks::new()),
        }
    }

    /// Advances by at most `work` units: one per document byte read or
    /// converted, one per cue compared while sorting, one per cue published
    /// or dropped and one per text byte compared with the cue before.
    pub fn poll(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<Status> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            match &mut self.phase {
                Phase::Decode(decoder) => {
                    let Some(converted) = decoder.advance(self.source.as_ref(), work)? else {
                        return Ok(Status::Yield);
                    };
                    #[cfg(feature = "reference-trace")]
                    {
                        self.line_ends = Some(decoder.take_line_ends());
                    }
                    self.source = converted;
                    self.phase =
                        Self::parse_phase(&self.pool, &self.source, self.syntax, self.limits);
                }
                Phase::SubRip(lines, parser) => {
                    let source = self.source.as_ref();
                    loop {
                        let Some(line) = lines.next(source, work) else {
                            return Ok(Status::Yield);
                        };
                        if let Err(error) =
                            parser.line(source, line, &mut self.entries, self.timestamp_width)
                        {
                            lines.retain(line);
                            return Err(error);
                        }
                        if line == Line::End {
                            break;
                        }
                    }
                    if self.entries.entries.is_empty() {
                        self.phase = Phase::Finished;
                        continue;
                    }
                    let text = parser.finish()?;
                    #[cfg(feature = "reference-trace")]
                    {
                        self.parsed_source = Some(self.source.clone());
                    }
                    self.source = text;
                    self.phase = Phase::Sort { paid: 0 };
                }
                Phase::WebVtt(blocks) => {
                    let source = self.source.as_ref();
                    loop {
                        match blocks.next(source, work) {
                            None => return Ok(Status::Yield),
                            Some(Block::End) => break,
                            Some(Block::Text(span)) => match webvtt::block(
                                source,
                                span,
                                &mut self.entries,
                                self.timestamp_width,
                            ) {
                                Ok(true) => {}
                                Ok(false) => break,
                                Err(error) => {
                                    blocks.repeat(span);
                                    return Err(error);
                                }
                            },
                        }
                    }
                    self.phase = if self.entries.entries.is_empty() {
                        Phase::Finished
                    } else {
                        Phase::Sort { paid: 0 }
                    };
                }
                Phase::Sort { paid } => {
                    let entries = self.entries.entries.as_mut_slice();
                    let count = entries.len() as u64;
                    let cost = sort_work(count) + count;
                    *paid += work.take(cost - *paid);
                    if *paid < cost {
                        return Ok(Status::Yield);
                    }
                    entries.sort_unstable_by_key(|entry| (entry.start_ms, entry.order));
                    // A cue that ends before it starts lasts until the next.
                    for at in 1..entries.len() {
                        let next = entries[at].start_ms;
                        let entry = &mut entries[at - 1];
                        if entry.duration_ms < 0 {
                            entry.duration_ms = next - entry.start_ms;
                        }
                    }
                    self.phase = Phase::Publish { next: 0, paid: 0 };
                }
                Phase::Publish { next, paid } => {
                    let entries = self.entries.entries.as_slice();
                    let Some(entry) = entries.get(*next) else {
                        self.phase = Phase::Finished;
                        continue;
                    };
                    let text = &self.source;
                    let before = next.checked_sub(1).map(|before| &entries[before]);
                    let repeat = before.filter(|before| before.may_repeat(entry));
                    let cost = 1 + repeat.map_or(0, |_| entry.text.len() as u64);
                    *paid += work.take(cost - *paid);
                    if *paid < cost {
                        return Ok(Status::Yield);
                    }
                    *paid = 0;
                    *next += 1;
                    let bytes = text.as_ref();
                    if repeat.is_some_and(|before| {
                        bytes[before.text.clone()] == bytes[entry.text.clone()]
                    }) {
                        continue;
                    }
                    let slice = |range: &Range<usize>| text.slice(range.clone());
                    let cue = Cue {
                        start_ms: entry.start_ms,
                        duration_ms: entry.duration_ms,
                        text: slice(&entry.text)?,
                        identifier: entry.identifier.as_ref().map(slice).transpose()?,
                        settings: entry.settings.as_ref().map(slice).transpose()?,
                        #[cfg(feature = "reference-trace")]
                        offset: entry.offset,
                    };
                    return Ok(Status::Ready(cue));
                }
                Phase::Finished => return Ok(Status::End),
            }
        }
    }
}

/// Comparisons a sort of `count` cues makes at most, `count · ⌈log₂ count⌉`.
fn sort_work(count: u64) -> u64 {
    count * u64::from(u64::BITS - count.saturating_sub(1).leading_zeros())
}
