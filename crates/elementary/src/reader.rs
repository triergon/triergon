//! The frame-stream engine every elementary reader runs.
//!
//! A reader walks one source: leading ID3v2 tags, the format's opening (FLAC
//! metadata), a confirmed first sync, then access units until a trailing tag or the
//! end. Each unit is delimited from the bytes at the reader's position without
//! consuming them, so a step that runs out of input or work resumes where it stopped.
//! Bytes between frames go where the format's [`Gap`] policy puts them, which is where
//! FFmpeg's demuxer for that format puts them.
use crate::input::{Flow, Input, Wait};
use crate::stream::{Limits, Packet, ReaderEvent, SeekDetail, Track};
use crate::syntax::{Gap, Length, Plan, Prelude, Probe, SeekBasis, Syntax};
use crate::tags::{
    ID3V2_HEADER, Leading, TRAILING_DECIDE, TRAILING_PROBE, Tag, TagKind, Trailing, id3v2, trailing,
};
use std::sync::atomic::AtomicBool;

mod seek;
use seek::{Progress, Seeking};
use triergon_core::container::{
    ContainerReader, Event, ReaderStep, SeekMethod, SeekPolicy, SeekRequest,
};
use triergon_core::{
    Budget, BudgetVec, Error, InputCursor, InputRequest, InputToken, InputWindow, Result, Rounding,
    SourceCapabilities, SourceFailure, SourceId, SourceLocation, Step, TimeBase, WorkBudget,
};

/// A format an elementary [`Reader`] reads: [`crate::Flac`], [`crate::MpegAudio`],
/// [`crate::Adts`] or [`crate::Ac3`].
pub trait Format: Syntax {}

/// Bytes a sync scan examines before it drops what it has passed.
const SCAN_CHUNK: usize = 4096;

/// What follows a phase that consumes bytes.
#[derive(Clone, Copy, Debug)]
enum Then<H> {
    Leading,
    Prelude,
    Sync {
        scanned: u64,
    },
    /// A confirmed header starts the view.
    Found(H),
    /// The next unit, with this many bytes before its header.
    Frame(usize),
    Trailing,
    End,
}

/// Who keeps retained bytes.
#[derive(Clone, Copy, Debug)]
enum Owner {
    Tag(TagKind),
    Format,
}

/// The access unit being delimited. Offsets are from the start of the view.
// A stage enum costs 0.672% by value and 0.578% stepped in place on multichannel FLAC.
#[derive(Clone, Copy, Debug)]
struct Cut<H> {
    /// Bytes before the unit's first header that belong to its packet.
    lead: usize,
    unit: Option<H>,
    /// Start of the frame being measured.
    frame: usize,
    header: Option<H>,
    end: Option<usize>,
    /// Next candidate of a frame-end search.
    search: usize,
    /// A tentative recovery boundary during length search, or the next unscanned
    /// byte during resync after a known end.
    gap: usize,
}

impl<H: Copy> Cut<H> {
    fn at(lead: usize) -> Cut<H> {
        Cut {
            lead,
            unit: None,
            frame: lead,
            header: None,
            end: None,
            search: 0,
            gap: 0,
        }
    }

    fn found(header: H) -> Cut<H> {
        Cut {
            unit: Some(header),
            header: Some(header),
            ..Cut::at(0)
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Phase<H> {
    Leading,
    Prelude,
    Discard {
        left: u64,
        then: Then<H>,
    },
    Retain {
        len: usize,
        owner: Owner,
        then: Then<H>,
    },
    /// Searching for a confirmed sync from view offset `at`; `scanned` counts bytes
    /// already dropped.
    Sync {
        at: usize,
        scanned: u64,
    },
    Found(H),
    Frame(Cut<H>),
    Trailing,
    End,
    Failed(Error),
    DrainTag {
        offset: u64,
        kind: TagKind,
    },
}

/// What follows a delimited unit.
#[derive(Clone, Copy, Debug)]
enum After {
    /// The next unit, with this many bytes before its header.
    Frame {
        lead: usize,
    },
    /// Drop bytes, then the next unit.
    Drop(usize),
    Trailing,
    End,
}

impl After {
    /// Bytes to drop after the unit, and what follows them.
    fn then<H>(self) -> (u64, Then<H>) {
        match self {
            After::Frame { lead } => (0, Then::Frame(lead)),
            After::Drop(len) => (len as u64, Then::Frame(0)),
            After::Trailing => (0, Then::Trailing),
            After::End => (0, Then::End),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Unit<H> {
    len: usize,
    header: H,
    complete: bool,
    after: After,
}

/// A searched frame's end, or a later start when damage obscures that end.
enum Boundary {
    End(usize),
    RecoverAt(usize),
}

/// One stretch of a sync search, as far as the step's work allows.
enum Scan {
    /// A sync byte at this offset.
    Found(usize),
    /// No sync byte before this offset.
    Passed(usize),
    /// No work left.
    Spent,
}

/// Look for `sync` in `view` from `from`, charging one work unit per byte examined.
// Calling this scan out of line costs 1.6% on multichannel FLAC.
fn scan(view: &[u8], from: usize, sync: u8, work: &mut WorkBudget) -> Scan {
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

type Next = Flow<Option<Event<Packet, ReaderEvent>>>;

/// A resumable reader of one elementary audio stream. It performs no I/O: it asks
/// for byte ranges and accepts windows of any size. Errors other than backpressure
/// are sticky until [`ContainerReader::reset`].
#[derive(Debug)]
pub struct Reader<F: Format> {
    input: Input,
    format: F,
    limits: Limits,
    phase: Phase<F::Header>,
    /// The track and the active sequence's first header.
    opened: Option<(Track, F::Header)>,
    last: Option<F::Header>,
    tags: BudgetVec<Tag>,
    retained: usize,
    announce: bool,
    next_pts: i64,
    audio_start: Option<u64>,
    audio_end: Option<u64>,
    seeking: Option<Seeking<F::FrameClock>>,
    last_seek: Option<SeekDetail>,
    /// A confirmed new sequence follows the packet just delivered.
    sequence_pending: bool,
}

impl<F: Format> Reader<F> {
    /// A reader for one source, requesting windows of at most `window` bytes. Fails when
    /// `window` or [`Limits::frame_bytes`] is zero.
    pub fn new(
        pool: &Budget,
        source: SourceId,
        capabilities: SourceCapabilities,
        limits: Limits,
        window: usize,
    ) -> Result<Reader<F>> {
        if limits.frame_bytes == 0 {
            return Err(Error::Invalid("zero elementary stream limit"));
        }
        let cursor = InputCursor::new(pool, source, capabilities, window)?;
        let view = limits
            .frame_bytes
            .saturating_add(usize::try_from(limits.sync_scan_bytes).unwrap_or(usize::MAX))
            .saturating_add(4 * TRAILING_DECIDE);
        Ok(Reader {
            input: Input::new(cursor, view),
            format: F::new(pool, &limits),
            limits,
            phase: Phase::Leading,
            opened: None,
            last: None,
            tags: BudgetVec::new(pool),
            retained: 0,
            announce: false,
            next_pts: 0,
            audio_start: None,
            audio_end: None,
            seeking: None,
            last_seek: None,
            sequence_pending: false,
        })
    }

    /// The format's own facts: FLAC metadata, the MPEG audio information frame, ...
    pub fn format(&self) -> &F {
        &self.format
    }
    /// The stream's track, once its first frame is confirmed.
    pub fn stream(&self) -> Option<&Track> {
        self.opened.as_ref().map(|(track, _)| track)
    }

    pub(crate) fn has_opened(&self) -> bool {
        self.audio_start.is_some()
    }

    /// Tags found so far: ID3v2 at the start, ID3v1 and APEv2 once reached. Every
    /// entry is charged to the pool, including tags retained by length alone.
    pub fn tags(&self) -> &[Tag] {
        &self.tags
    }
    /// What the last completed seek did.
    pub fn last_seek(&self) -> Option<SeekDetail> {
        self.last_seek
    }
    /// The byte range the reader wants next.
    pub fn request(&self) -> InputRequest {
        self.input.cursor().request()
    }

    /// `Ready(true)` when the view holds `len` bytes, `Ready(false)` when the source
    /// ended first.
    fn need(
        &mut self,
        len: usize,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Flow<bool>> {
        Ok(match self.input.fill(len, work, cancel)? {
            None => Flow::Ready(true),
            Some(Wait::End) => Flow::Ready(false),
            Some(wait) => Flow::Wait(wait),
        })
    }

    /// Bytes from view offset `at` to the end of the source, when its length is known.
    fn remaining_after(&self, at: usize) -> Option<u64> {
        self.input
            .remaining_in_source()
            .map(|left| left.saturating_sub(at as u64))
    }

    fn continues(&self, header: &F::Header) -> bool {
        self.opened
            .as_ref()
            .is_none_or(|(_, reference)| self.format.continues(reference, header))
    }

    /// The next event, or why there is none yet. A full pool is an error here, which
    /// [`ContainerReader::step`] turns into [`Step::Backpressure`].
    fn advance(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<ReaderStep<Self>> {
        loop {
            let next = match self.phase {
                Phase::Leading => self.leading(work, cancel)?,
                Phase::Prelude => self.prelude(work, cancel)?,
                Phase::Discard { left, then } => self.discard(left, then, work, cancel)?,
                Phase::Retain { len, owner, then } => {
                    self.retain(len, owner, then, work, cancel)?
                }
                Phase::Sync { at, scanned } => self.sync(at, scanned, work, cancel)?,
                Phase::Found(header) => self.found(header, work, cancel)?,
                Phase::Frame(cut) => self.frame(cut, work, cancel)?,
                Phase::Trailing => self.trailing(work, cancel)?,
                Phase::DrainTag { offset, kind } => self.drain_tag(offset, kind, work, cancel)?,
                Phase::Failed(error) => return Err(error),
                Phase::End => {
                    if F::SEQUENCE_CLOCK_HZ != 0
                        && self.sequence_pending
                        && let Probe::Header(header) = self.format.probe(self.input.view())
                    {
                        return self.change_sequence(header).map(Step::Ready);
                    }
                    return Ok(Step::End(SourceLocation {
                        source: self.input.cursor().source(),
                        offset: self.input.position(),
                    }));
                }
            };
            match next {
                Flow::Ready(None) => {}
                Flow::Ready(Some(event)) => return Ok(Step::Ready(event)),
                Flow::Wait(Wait::Input(request)) => {
                    return Ok(Step::NeedInput(request));
                }
                Flow::Wait(Wait::Yield) => return Ok(Step::Yield),
                Flow::Wait(Wait::End) => self.phase = Phase::End,
            }
        }
    }

    // --- Opening ------------------------------------------------------------------

    fn leading(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<Next> {
        if let Flow::Wait(wait) = self.need(ID3V2_HEADER, work, cancel)? {
            return Ok(Flow::Wait(wait));
        }
        self.phase = match id3v2(self.input.view()) {
            Leading::Tag(len) => self.keep(len, Owner::Tag(TagKind::Id3v2), Then::Leading)?,
            Leading::No | Leading::Short => Phase::Prelude,
        };
        Ok(Flow::Ready(None))
    }

    /// Retain `len` bytes if the limits allow it, or record their length and drop them.
    fn keep(&mut self, len: u64, owner: Owner, then: Then<F::Header>) -> Result<Phase<F::Header>> {
        let room = self.limits.retained_metadata_bytes - self.retained;
        Ok(match usize::try_from(len) {
            Ok(len) if len <= room && len <= self.limits.frame_bytes => {
                self.retained += len;
                Phase::Retain { len, owner, then }
            }
            _ => {
                if let Owner::Tag(kind) = owner {
                    self.record(Tag {
                        kind,
                        offset: self.input.position(),
                        len,
                        bytes: None,
                    })?;
                }
                Phase::Discard { left: len, then }
            }
        })
    }

    fn record(&mut self, tag: Tag) -> Result<()> {
        self.tags.try_push(tag).map_err(|refused| refused.error)
    }

    fn prelude(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<Next> {
        let mut at_end = false;
        loop {
            match self.format.prelude(self.input.view(), at_end)? {
                Prelude::Need(len) => match self.need(len, work, cancel)? {
                    Flow::Wait(wait) => return Ok(Flow::Wait(wait)),
                    Flow::Ready(true) => {}
                    Flow::Ready(false) if at_end => return Err(Error::Truncated),
                    Flow::Ready(false) => at_end = true,
                },
                Prelude::Skip(len) => {
                    self.phase = Phase::Discard {
                        left: len,
                        then: Then::Prelude,
                    };
                    return Ok(Flow::Ready(None));
                }
                Prelude::Keep(len) => {
                    let phase = self.keep(len, Owner::Format, Then::Prelude)?;
                    if matches!(phase, Phase::Discard { .. }) {
                        self.format.omit(len)?;
                    }
                    self.phase = phase;
                    return Ok(Flow::Ready(None));
                }
                Prelude::Done => {
                    self.phase = Phase::Sync { at: 0, scanned: 0 };
                    return Ok(Flow::Ready(None));
                }
            }
        }
    }

    fn discard(
        &mut self,
        mut left: u64,
        then: Then<F::Header>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Next> {
        while left > 0 {
            match self.input.skip(left, work, cancel)? {
                Flow::Ready(count) => left -= count,
                // A stream header that runs past the end leaves no stream to read.
                Flow::Wait(Wait::End) if matches!(then, Then::Prelude) => {
                    return Err(Error::Truncated);
                }
                Flow::Wait(Wait::End) => return Ok(Flow::Wait(Wait::End)),
                Flow::Wait(wait) => {
                    self.phase = Phase::Discard { left, then };
                    return Ok(Flow::Wait(wait));
                }
            }
        }
        self.phase = Self::resume(then);
        Ok(Flow::Ready(None))
    }

    fn resume(then: Then<F::Header>) -> Phase<F::Header> {
        match then {
            Then::Leading => Phase::Leading,
            Then::Prelude => Phase::Prelude,
            Then::Sync { scanned } => Phase::Sync { at: 0, scanned },
            Then::Found(header) => Phase::Found(header),
            Then::Frame(lead) => Phase::Frame(Cut::at(lead)),
            Then::Trailing => Phase::Trailing,
            Then::End => Phase::End,
        }
    }

    fn retain(
        &mut self,
        len: usize,
        owner: Owner,
        then: Then<F::Header>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Next> {
        match self.need(len, work, cancel)? {
            Flow::Wait(wait) => return Ok(Flow::Wait(wait)),
            Flow::Ready(false) => return Err(Error::Truncated),
            Flow::Ready(true) => {}
        }
        // Reserve the entries before taking their bytes so backpressure can retry.
        match owner {
            Owner::Tag(_) => self.tags.try_reserve(1)?,
            Owner::Format => self.format.reserve_metadata(len)?,
        }
        let offset = self.input.position();
        let Some(bytes) = self.input.take(len, work, cancel)? else {
            return Ok(Flow::Wait(Wait::Yield));
        };
        match owner {
            Owner::Tag(kind) => self.record(Tag {
                kind,
                offset,
                len: len as u64,
                bytes: Some(bytes),
            })?,
            Owner::Format => self.format.keep(bytes)?,
        }
        self.phase = Self::resume(then);
        Ok(Flow::Ready(None))
    }

    // --- Synchronisation ----------------------------------------------------------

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
            .min(limit + F::PROBE))
    }

    fn sync(
        &mut self,
        mut at: usize,
        scanned: u64,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Next> {
        loop {
            if scanned + at as u64 > self.limits.sync_scan_bytes {
                return Err(Error::Policy("no frame sync within the scan limit"));
            }
            if at >= SCAN_CHUNK {
                // Drop what the scan has passed: a candidate needs only what follows it.
                self.phase = Phase::Discard {
                    left: at as u64,
                    then: Then::Sync {
                        scanned: scanned + at as u64,
                    },
                };
                return Ok(Flow::Ready(None));
            }
            let at_end = match self.need(at + F::PROBE, work, cancel)? {
                Flow::Wait(wait) => {
                    self.phase = Phase::Sync { at, scanned };
                    return Ok(Flow::Wait(wait));
                }
                Flow::Ready(_) => self.input.ended(),
            };
            let view = self.input.view();
            let candidate = match scan(view, at, F::SYNC, work) {
                Scan::Found(candidate) => candidate,
                Scan::Passed(next) if next < view.len() || !at_end => {
                    at = next;
                    continue;
                }
                Scan::Passed(_) => return self.sync_exhausted(),
                Scan::Spent => {
                    self.phase = Phase::Sync { at, scanned };
                    return Ok(Flow::Wait(Wait::Yield));
                }
            };
            let header = match self.format.probe(&view[candidate..]) {
                Probe::Header(header) if F::SEQUENCE_CLOCK_HZ != 0 || self.continues(&header) => {
                    header
                }
                Probe::Short if !at_end => {
                    at = candidate;
                    if let Flow::Wait(wait) = self.need(candidate + F::PROBE, work, cancel)? {
                        self.phase = Phase::Sync { at, scanned };
                        return Ok(Flow::Wait(wait));
                    }
                    continue;
                }
                _ => {
                    at = candidate + 1;
                    continue;
                }
            };
            match self.chain(view, candidate, header, F::CONFIRM, at_end) {
                Ok(true) => {
                    self.phase = if candidate == 0 {
                        Phase::Found(header)
                    } else {
                        Phase::Discard {
                            left: candidate as u64,
                            then: Then::Found(header),
                        }
                    };
                    if let Some(seeking) = self.seeking.as_mut() {
                        seeking.scanned += scanned + candidate as u64;
                    }
                    return Ok(Flow::Ready(None));
                }
                Ok(false) => at = candidate + 1,
                Err(len) => {
                    at = candidate;
                    if let Flow::Wait(wait) = self.need(len, work, cancel)? {
                        self.phase = Phase::Sync { at, scanned };
                        return Ok(Flow::Wait(wait));
                    }
                }
            }
        }
    }

    /// The source ended without a sync.
    fn sync_exhausted(&mut self) -> Result<Next> {
        if let Some(mut seeking) = self.seeking {
            let plan = match seeking.progress {
                // No frame starts after the probe: the target lies before it.
                Progress::Bisect { low, clock, .. } => Plan::Bisect {
                    low,
                    high: seeking.probe,
                    method: seeking.method,
                    clock,
                },
                // The estimate fell past the last frame: count from the start instead.
                Progress::Estimate { start } => {
                    seeking.method = SeekMethod::Restart;
                    seeking.basis = SeekBasis::Exact;
                    Plan::Scan(start)
                }
                Progress::Forward | Progress::VerifyEstimate { .. } => {
                    self.seeking = None;
                    return Ok(Flow::Wait(Wait::End));
                }
            };
            return self
                .jump(seeking, plan)
                .map(|request| Flow::Wait(Wait::Input(request)));
        }
        if self.opened.is_none() {
            return Err(Error::Invalid("no frame in the source"));
        }
        Ok(Flow::Wait(Wait::End))
    }

    /// A confirmed header starts the view.
    fn found(
        &mut self,
        header: F::Header,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Next> {
        if F::SEQUENCE_CLOCK_HZ != 0 && !self.continues(&header) {
            return self
                .change_sequence(header)
                .map(|event| Flow::Ready(Some(event)));
        }
        if let Some(seeking) = self.seeking {
            return self.seek_found(seeking, header);
        }
        if self.opened.is_none() {
            let facts = self.format.adopt(&header, self.input.cursor().budget())?;
            let time_base = TimeBase::new(1, u64::from(facts.sample_rate))?;
            self.opened = Some((Track { facts, time_base }, header));
            self.announce = true;
        }
        if !self.announce {
            self.phase = Phase::Frame(Cut::found(header));
            return Ok(Flow::Ready(None));
        }
        let offset = self.input.position();
        let mut start = offset;
        if let Some(len) = self.format.inspect_first(&header) {
            if let Flow::Wait(wait) = self.need(len, work, cancel)? {
                return Ok(Flow::Wait(wait));
            }
            let view = self.input.view();
            let frame = &view[..len.min(view.len())];
            let length = self.input.capabilities().length;
            if self.format.describes(frame, &header, offset, length) {
                start += len as u64;
                self.phase = Phase::Discard {
                    left: len as u64,
                    then: Then::Frame(0),
                };
            } else {
                self.phase = Phase::Frame(Cut::found(header));
            }
        } else {
            self.phase = Phase::Frame(Cut::found(header));
        }
        self.audio_start = Some(start);
        self.announce = false;
        if let (Some((track, _)), Some(duration)) = (self.opened.as_mut(), self.format.duration()) {
            track.facts.duration = Some(duration);
        }
        Ok(Flow::Ready(Some(Event::Other(ReaderEvent::Opened))))
    }

    /// Install the track for a confirmed sequence before delivering its first packet.
    #[cold]
    fn change_sequence(&mut self, header: F::Header) -> Result<Event<Packet, ReaderEvent>> {
        let Some(track) = self.stream() else {
            return Err(Error::Closed);
        };
        let old_base = track.time_base();
        let old_rate = track.sample_rate();
        let facts = self.format.adopt(&header, self.input.cursor().budget())?;
        let time_base = if old_rate == facts.sample_rate {
            old_base
        } else {
            TimeBase::new(1, F::SEQUENCE_CLOCK_HZ)?
        };
        self.next_pts = old_base.rescale(self.next_pts, time_base, Rounding::Floor)?;
        if let Some(seeking) = &mut self.seeking {
            seeking.target = seeking
                .requested
                .to_i64_ticks(time_base, Rounding::Floor)?
                .max(0) as u64;
        }
        self.opened = Some((Track { facts, time_base }, header));
        self.sequence_pending = false;
        self.phase = Phase::Frame(Cut::found(header));
        Ok(Event::Other(ReaderEvent::SequenceChanged))
    }

    // --- Access units -------------------------------------------------------------

    fn frame(
        &mut self,
        mut cut: Cut<F::Header>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Next> {
        match self.delimit(&mut cut, work, cancel)? {
            Flow::Wait(wait) => {
                self.phase = Phase::Frame(cut);
                Ok(Flow::Wait(wait))
            }
            Flow::Ready(None) => Ok(Flow::Ready(None)),
            Flow::Ready(Some(unit)) => self.emit(cut, unit, work, cancel),
        }
    }

    /// Find the extent of the unit at `cut` and what follows it. `Ready(None)` when no
    /// header starts the unit.
    fn delimit(
        &mut self,
        cut: &mut Cut<F::Header>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Flow<Option<Unit<F::Header>>>> {
        loop {
            let header = if let Some(header) = cut.header {
                header
            } else {
                let at_end = match self.need(cut.frame + F::PROBE, work, cancel)? {
                    Flow::Wait(wait) => return Ok(Flow::Wait(wait)),
                    Flow::Ready(_) => self.input.ended(),
                };
                let view = self.input.view();
                if at_end && cut.frame >= view.len() {
                    // Bytes after the last frame that start none (FFmpeg delivers them).
                    return Ok(match (cut.lead, self.last) {
                        (0, _) | (_, None) => Flow::Wait(Wait::End),
                        (lead, Some(header)) => Flow::Ready(Some(Unit {
                            len: lead.min(view.len()),
                            header,
                            complete: false,
                            after: After::End,
                        })),
                    });
                }
                match self.format.probe(&view[cut.frame..]) {
                    Probe::Header(header) if self.continues(&header) => header,
                    _ => {
                        debug_assert_eq!(cut.frame, cut.lead);
                        self.phase = Phase::Sync { at: 0, scanned: 0 };
                        return Ok(Flow::Ready(None));
                    }
                }
            };
            cut.header = Some(header);
            let unit = *cut.unit.get_or_insert(header);
            let end = match cut.end {
                Some(end) => end,
                None => match self.format.length(&header) {
                    Length::Known(len) => cut.frame + len,
                    Length::Search { minimum } => {
                        match self.search_end(cut, header, minimum, work, cancel)? {
                            Flow::Wait(wait) => return Ok(Flow::Wait(wait)),
                            Flow::Ready(Boundary::End(end)) => end,
                            Flow::Ready(Boundary::RecoverAt(next)) => {
                                if let Some(seeking) = &mut self.seeking {
                                    seeking.scanned += next as u64;
                                }
                                self.phase = Phase::Discard {
                                    left: next as u64,
                                    then: Then::Frame(0),
                                };
                                return Ok(Flow::Ready(None));
                            }
                        }
                    }
                },
            };
            if end - cut.lead > self.limits.frame_bytes {
                return Err(Error::Limit {
                    requested: end - cut.lead,
                    maximum: self.limits.frame_bytes,
                });
            }
            cut.end = Some(end);
            let mut at_end = match self.need(end + F::PROBE.max(TRAILING_PROBE), work, cancel)? {
                Flow::Wait(wait) => return Ok(Flow::Wait(wait)),
                Flow::Ready(_) => self.input.ended(),
            };
            let view_len = self.input.view().len();
            if end > view_len {
                return Ok(Flow::Ready(Some(Unit {
                    len: view_len,
                    header: unit,
                    complete: false,
                    after: After::End,
                })));
            }
            if end == view_len && at_end {
                return Ok(Flow::Ready(Some(Unit {
                    len: end,
                    header: unit,
                    complete: true,
                    after: After::End,
                })));
            }
            let mut decision =
                trailing(&self.input.view()[end..], self.remaining_after(end), at_end);
            if decision == Trailing::Undecided {
                at_end = match self.need(end + TRAILING_DECIDE, work, cancel)? {
                    Flow::Wait(wait) => return Ok(Flow::Wait(wait)),
                    Flow::Ready(_) => self.input.ended(),
                };
                decision = trailing(&self.input.view()[end..], self.remaining_after(end), at_end);
            }
            if let Trailing::Tag(_) = decision {
                return Ok(Flow::Ready(Some(Unit {
                    len: end,
                    header: unit,
                    complete: true,
                    after: After::Trailing,
                })));
            }
            if let Probe::Header(next) = self.format.probe(&self.input.view()[end..])
                && self.continues(&next)
            {
                if self.format.joins(&unit, &next) {
                    cut.frame = end;
                    cut.header = Some(next);
                    cut.end = None;
                    continue;
                }
                return Ok(Flow::Ready(Some(Unit {
                    len: end,
                    header: unit,
                    complete: true,
                    after: After::Frame { lead: 0 },
                })));
            }
            if F::SEQUENCE_CLOCK_HZ != 0
                && let Probe::Header(next) = self.format.probe(&self.input.view()[end..])
            {
                match self.confirmed_sequence(end, &next, work, cancel)? {
                    Flow::Wait(wait) => return Ok(Flow::Wait(wait)),
                    Flow::Ready(true) => {
                        self.sequence_pending = true;
                        return Ok(Flow::Ready(Some(Unit {
                            len: end,
                            header: unit,
                            complete: true,
                            after: After::End,
                        })));
                    }
                    Flow::Ready(false) => {}
                }
            }
            let found = match self.resync(cut, end, work, cancel)? {
                Flow::Wait(wait) => return Ok(Flow::Wait(wait)),
                Flow::Ready(found) => found,
            };
            let view_len = self.input.view().len();
            let (len, after) = match (F::GAP, found) {
                (Gap::AppendToPrevious, Some(next)) => (next, After::Frame { lead: 0 }),
                (Gap::AppendToPrevious, None) => (view_len, After::End),
                (Gap::PrependToNext, Some(next)) => (end, After::Frame { lead: next - end }),
                (Gap::PrependToNext, None) => (
                    end,
                    After::Frame {
                        lead: view_len - end,
                    },
                ),
                (Gap::Drop, Some(next)) => (end, After::Drop(next - end)),
                (Gap::Drop, None) => (end, After::End),
            };
            return Ok(Flow::Ready(Some(Unit {
                len,
                header: unit,
                complete: true,
                after,
            })));
        }
    }

    /// Whether `next`, the header after the frame ending at `end`, which does not
    /// continue the stream, starts a new sequence: its declared end has another
    /// header, a trailing tag or the source end. Otherwise it is a false sync
    /// to search past.
    #[cold]
    fn confirmed_sequence(
        &mut self,
        end: usize,
        next: &F::Header,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Flow<bool>> {
        let Length::Known(len) = self.format.length(next) else {
            return Ok(Flow::Ready(false));
        };
        let after = end + len;
        let at_end = match self.need(after + F::PROBE.max(TRAILING_PROBE), work, cancel)? {
            Flow::Wait(wait) => return Ok(Flow::Wait(wait)),
            Flow::Ready(_) => self.input.ended(),
        };
        let view = self.input.view();
        Ok(Flow::Ready(view.get(after..).is_some_and(|rest| {
            matches!(self.format.probe(rest), Probe::Header(_))
                || at_end && rest.is_empty()
                || matches!(
                    trailing(rest, self.remaining_after(after), at_end),
                    Trailing::Tag(_)
                )
        })))
    }

    /// Search for the end of a frame whose header gives no length: the next header of
    /// the stream that the format accepts as its end, or the end of the audio.
    fn search_end(
        &mut self,
        cut: &mut Cut<F::Header>,
        header: F::Header,
        minimum: usize,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Flow<Boundary>> {
        let mut p = cut.search.max(cut.frame + minimum.max(1));
        loop {
            let at_end = match self.need(p + F::PROBE, work, cancel)? {
                Flow::Wait(wait) => {
                    cut.search = p;
                    return Ok(Flow::Wait(wait));
                }
                Flow::Ready(_) => self.input.ended(),
            };
            if p - cut.frame > self.limits.frame_bytes {
                return Err(Error::Limit {
                    requested: p - cut.frame,
                    maximum: self.limits.frame_bytes,
                });
            }
            let view = self.input.view();
            let candidate = match scan(view, p, F::SYNC, work) {
                Scan::Found(candidate) => candidate,
                Scan::Passed(next) if next < view.len() || !at_end => {
                    p = next;
                    continue;
                }
                Scan::Passed(_) => {
                    let end = self.tail_end(cut.frame, minimum);
                    let boundary = if cut.gap != 0
                        && view.get(cut.gap..end).is_some_and(|frame| {
                            matches!(self.format.probe(frame), Probe::Header(header)
                                if matches!(self.format.length(&header), Length::Search { minimum }
                                    if frame.len() >= minimum)
                                    && self.format.checks(frame))
                        }) {
                        Boundary::RecoverAt(cut.gap)
                    } else if self
                        .format
                        .max_frame_size()
                        .is_some_and(|max| end - cut.frame > max)
                        && !self.format.checks(&view[cut.frame..end])
                    {
                        Boundary::RecoverAt(end)
                    } else {
                        Boundary::End(end)
                    };
                    return Ok(Flow::Ready(boundary));
                }
                Scan::Spent => {
                    cut.search = p;
                    return Ok(Flow::Wait(Wait::Yield));
                }
            };
            match self.format.probe(&view[candidate..]) {
                Probe::Header(next) if self.continues(&next) => {
                    if self.format.numbers_on(&header, &next)
                        || self.format.checks(&view[cut.frame..candidate])
                    {
                        return Ok(Flow::Ready(Boundary::End(candidate)));
                    }
                    if self.format.follows_gap(&header, &next)
                        && let Some(start) = self.confirm_recovery(&mut cut.gap, next, candidate)
                    {
                        return Ok(Flow::Ready(Boundary::RecoverAt(start)));
                    }
                    p = candidate + 1;
                }
                Probe::Short if !at_end => {
                    p = candidate;
                    if let Flow::Wait(wait) = self.need(candidate + F::PROBE, work, cancel)? {
                        cut.search = p;
                        return Ok(Flow::Wait(wait));
                    }
                }
                _ => p = candidate + 1,
            }
        }
    }

    /// A valid header after a numbering gap is tentative until a frame check
    /// confirms it. Two successive header checks and the declared byte bound can
    /// also locate a damaged frame whose decoder will decide whether to use it.
    #[cold]
    fn confirm_recovery(
        &self,
        tentative: &mut usize,
        next: F::Header,
        candidate: usize,
    ) -> Option<usize> {
        let start = std::mem::replace(tentative, candidate);
        if start == 0 {
            return None;
        }
        let frame = &self.input.view()[start..candidate];
        let Probe::Header(header) = self.format.probe(frame) else {
            return None;
        };
        let Length::Search { minimum } = self.format.length(&header) else {
            return None;
        };
        if frame.len() < minimum {
            return None;
        }
        (self.format.checks(frame)
            || self
                .format
                .max_frame_size()
                .is_some_and(|max| frame.len() <= max)
                && self.format.numbers_on(&header, &next))
        .then_some(start)
    }

    /// The end of the last frame when the search reached the end of the source: before
    /// a trailing tag if the frame's own check confirms that end, else the source end.
    fn tail_end(&self, frame: usize, minimum: usize) -> usize {
        let view = self.input.view();
        let earliest = frame + minimum;
        let confirmed = |end: usize| self.format.checks(&view[frame..end]);
        if let Some(ape) = view
            .get(earliest..)
            .and_then(|rest| rest.windows(8).position(|w| w == b"APETAGEX"))
            .map(|at| earliest + at)
            && confirmed(ape)
        {
            return ape;
        }
        let id3v1 = view.len().saturating_sub(128);
        if id3v1 >= earliest && view[id3v1..].starts_with(b"TAG") && confirmed(id3v1) {
            return id3v1;
        }
        view.len()
    }

    /// The next confirmed header of the stream after a frame ending at `end`, `None`
    /// when the source ends first.
    fn resync(
        &mut self,
        cut: &mut Cut<F::Header>,
        end: usize,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Flow<Option<usize>>> {
        let mut q = cut.gap.max(end + 1);
        loop {
            if (q - end) as u64 > self.limits.sync_scan_bytes {
                return Err(Error::Policy("frame sync lost beyond the scan limit"));
            }
            let at_end = match self.need(q + F::PROBE, work, cancel)? {
                Flow::Wait(wait) => {
                    cut.gap = q;
                    return Ok(Flow::Wait(wait));
                }
                Flow::Ready(_) => self.input.ended(),
            };
            let view = self.input.view();
            let candidate = match scan(view, q, F::SYNC, work) {
                Scan::Found(candidate) => candidate,
                Scan::Passed(next) if next < view.len() || !at_end => {
                    q = next;
                    continue;
                }
                Scan::Passed(_) => return Ok(Flow::Ready(None)),
                Scan::Spent => {
                    cut.gap = q;
                    return Ok(Flow::Wait(Wait::Yield));
                }
            };
            let header = match self.format.probe(&view[candidate..]) {
                Probe::Header(header) if F::SEQUENCE_CLOCK_HZ != 0 || self.continues(&header) => {
                    header
                }
                Probe::Short if !at_end => {
                    q = candidate;
                    if let Flow::Wait(wait) = self.need(candidate + F::PROBE, work, cancel)? {
                        cut.gap = q;
                        return Ok(Flow::Wait(wait));
                    }
                    continue;
                }
                _ => {
                    q = candidate + 1;
                    continue;
                }
            };
            match self.chain(view, candidate, header, 1, at_end) {
                Ok(true) => return Ok(Flow::Ready(Some(candidate))),
                Ok(false) => q = candidate + 1,
                Err(len) => {
                    q = candidate;
                    if let Flow::Wait(wait) = self.need(len, work, cancel)? {
                        cut.gap = q;
                        return Ok(Flow::Wait(wait));
                    }
                }
            }
        }
    }

    /// Deliver, skip or land on a delimited unit.
    fn emit(
        &mut self,
        cut: Cut<F::Header>,
        unit: Unit<F::Header>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Next> {
        let header = unit.header;
        let pts = self
            .format
            .first_sample(&header)
            .map_or(Ok(self.next_pts), i64::try_from)
            .map_err(|_| Error::Overflow)?;
        let mut duration = self.format.samples(&header);
        if F::SEQUENCE_CLOCK_HZ != 0
            && let Some(track) = self.stream()
        {
            duration *= self
                .format
                .ticks_per_sample(&header, track.time_base().denominator());
        }
        let (extra, then) = unit.after.then();
        if let Some(seeking) = self.seeking.as_mut()
            && matches!(
                seeking.progress,
                Progress::Forward | Progress::VerifyEstimate { .. }
            )
        {
            let preroll = match seeking.policy {
                SeekPolicy::PreviousRandomAccess => 0,
                SeekPolicy::PlaybackPreroll => i64::from(F::PREROLL),
            };
            let reach = pts + i64::from(duration) * (1 + preroll);
            let target = i64::try_from(seeking.target).map_err(|_| Error::Overflow)?;
            if reach <= target
                && (!matches!(unit.after, After::End)
                    || F::SEQUENCE_CLOCK_HZ != 0 && self.sequence_pending)
            {
                // Before the target: read past the unit without delivering it.
                self.next_pts = pts + i64::from(duration);
                seeking.scanned += unit.len as u64;
                self.phase = Phase::Discard {
                    left: unit.len as u64 + extra,
                    then,
                };
                return Ok(Flow::Ready(None));
            }
            let seeking = *seeking;
            self.phase = Phase::Frame(cut);
            return Ok(Flow::Ready(Some(Event::Seek(self.land(seeking, pts)?))));
        }
        let offset = self.input.position();
        let Some(data) = self.input.take(unit.len, work, cancel)? else {
            self.phase = Phase::Frame(cut);
            return Ok(Flow::Wait(Wait::Yield));
        };
        // A separate time base grew the reader and cost 0.193% on six-channel FLAC.
        let track = self.stream();
        debug_assert!(track.is_some(), "the frame phase requires an open stream");
        let Some(track) = track else {
            return Ok(Flow::Wait(Wait::End));
        };
        let packet = Packet {
            data,
            offset,
            pts,
            duration,
            time_base: track.time_base(),
            trim: self.format.trim(pts, &header),
            complete: unit.complete,
        };
        self.next_pts = pts + i64::from(duration);
        self.last = Some(header);
        self.phase = if extra > 0 {
            Phase::Discard { left: extra, then }
        } else {
            Self::resume(then)
        };
        Ok(Flow::Ready(Some(Event::Packet(packet))))
    }

    fn trailing(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<Next> {
        let at_end = match self.need(TRAILING_DECIDE, work, cancel)? {
            Flow::Wait(wait) => return Ok(Flow::Wait(wait)),
            Flow::Ready(_) => self.input.ended(),
        };
        let kind = match trailing(self.input.view(), self.input.remaining_in_source(), at_end) {
            Trailing::Tag(kind) => kind,
            _ => TagKind::Ape,
        };
        self.audio_end = Some(self.input.position());
        // An APE tag runs to the end, with any ID3v1 after it.
        let len = match (kind, self.input.remaining_in_source()) {
            (TagKind::Id3v1, _) => 128,
            (_, Some(left)) => left,
            (_, None) => {
                let room = (self.limits.retained_metadata_bytes - self.retained)
                    .min(self.limits.frame_bytes);
                match self.need(room.saturating_add(1), work, cancel)? {
                    Flow::Wait(wait) => return Ok(Flow::Wait(wait)),
                    Flow::Ready(true) => {
                        self.phase = Phase::DrainTag {
                            offset: self.input.position(),
                            kind,
                        };
                        return Ok(Flow::Ready(None));
                    }
                    Flow::Ready(false) => self.input.view().len() as u64,
                }
            }
        };
        self.phase = self.keep(len, Owner::Tag(kind), Then::End)?;
        Ok(Flow::Ready(None))
    }

    // Keep trailing-tag storage out of the packet dispatch.
    #[cold]
    #[inline(never)]
    fn drain_tag(
        &mut self,
        offset: u64,
        kind: TagKind,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Next> {
        loop {
            let available = self.input.view().len().max(1) as u64;
            match self.input.skip(available, work, cancel)? {
                Flow::Ready(_) => {}
                Flow::Wait(Wait::End) => {
                    self.record(Tag {
                        kind,
                        offset,
                        len: self.input.position() - offset,
                        bytes: None,
                    })?;
                    return Ok(Flow::Wait(Wait::End));
                }
                Flow::Wait(wait) => return Ok(Flow::Wait(wait)),
            }
        }
    }
}

impl<F: Format> triergon_core::source::Provide for Reader<F> {
    fn provide(&mut self, window: &InputWindow) -> Result<()> {
        self.input.cursor_mut().provide(window)
    }
    fn finish(&mut self, source: SourceId, token: InputToken) -> Result<()> {
        self.input.cursor_mut().finish(source, token)
    }
    fn fail(&mut self, source: SourceId, token: InputToken, failure: SourceFailure) -> Result<()> {
        self.input.cursor_mut().fail(source, token, failure)
    }
}

impl<F: Format> ContainerReader for Reader<F> {
    type Packet = Packet;
    type Track = Track;
    /// The track is known.
    type Other = ReaderEvent;

    /// Keeps nothing: the stream is found again from the source start.
    fn reset(&mut self) -> Result<InputRequest> {
        self.phase = Phase::Leading;
        self.sequence_pending = false;
        self.opened = None;
        self.last = None;
        self.tags.clear();
        self.retained = 0;
        self.announce = false;
        self.next_pts = 0;
        self.audio_start = None;
        self.audio_end = None;
        self.seeking = None;
        self.last_seek = None;
        self.format.reset();
        self.input.reset(0)
    }
    #[inline]
    fn step(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<ReaderStep<Self>> {
        self.advance(work, cancel).or_else(|error| {
            error
                .into_step()
                .inspect_err(|&error| self.phase = Phase::Failed(error))
        })
    }
    /// Seek the stream's track; a [`Event::Seek`] receipt arrives before the first packet
    /// at the landing point.
    fn request_seek(&mut self, request: SeekRequest) -> Result<InputRequest> {
        if let Phase::Failed(error) = self.phase {
            return Err(error);
        }
        self.start_seek(request)
    }
    fn track_count(&self) -> usize {
        usize::from(self.opened.is_some())
    }
    fn track(&self, index: usize) -> Option<&Track> {
        self.stream().filter(|_| index == 0)
    }
    fn capabilities(&self) -> SourceCapabilities {
        self.input.capabilities()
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
