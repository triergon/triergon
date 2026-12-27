//! The frame-stream engine every elementary reader runs.
//!
//! A reader walks one source: leading ID3v2 tags, the format's opening (FLAC
//! metadata), a confirmed first sync, then access units until a trailing tag or the
//! end. Each unit is delimited from the bytes at the reader's position without
//! consuming them, so a step that runs out of input or work resumes where it stopped.
//! Bytes between frames go where the format's [`Gap`](crate::syntax::Gap) policy puts
//! them, which is where FFmpeg's demuxer for that format puts them.
use crate::input::{Flow, Input, Wait};
use crate::stream::{Limits, Packet, ReaderEvent, SeekDetail, Track};
use crate::syntax::{Prelude, Probe, Syntax};
use crate::tags::{
    ID3V2_HEADER, Leading, TRAILING_DECIDE, Tag, TagKind, Trailing, id3v2, trailing,
};
use std::sync::atomic::AtomicBool;
use triergon_core::container::{ContainerReader, Event, ReaderStep, SeekRequest};
use triergon_core::{
    Budget, BudgetVec, Error, InputCursor, InputRequest, InputToken, InputWindow, Result, Rounding,
    SourceCapabilities, SourceFailure, SourceId, SourceLocation, Step, TimeBase, WorkBudget,
};

mod seek;
mod sync;
mod unit;
use seek::Seeking;
use unit::Cut;

/// A format an elementary [`Reader`] reads: [`crate::Flac`], [`crate::MpegAudio`],
/// [`crate::Adts`] or [`crate::Ac3`].
pub trait Format: Syntax {}
impl<F: Syntax> Format for F {}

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
    /// The open track's time base, held here so each packet reads it without asking
    /// whether a track is open.
    packet_time_base: TimeBase,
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
            packet_time_base: TimeBase::new(1, 1)?,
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
        self.phase = loop {
            match self.format.prelude(self.input.view(), at_end)? {
                Prelude::Need(len) => match self.need(len, work, cancel)? {
                    Flow::Wait(wait) => return Ok(Flow::Wait(wait)),
                    Flow::Ready(true) => {}
                    Flow::Ready(false) if at_end => return Err(Error::Truncated),
                    Flow::Ready(false) => at_end = true,
                },
                Prelude::Skip(left) => {
                    break Phase::Discard {
                        left,
                        then: Then::Prelude,
                    };
                }
                Prelude::Keep(len) => {
                    let phase = self.keep(len, Owner::Format, Then::Prelude)?;
                    if matches!(phase, Phase::Discard { .. }) {
                        self.format.omit()?;
                    }
                    break phase;
                }
                Prelude::Done => break Phase::Sync { at: 0, scanned: 0 },
            }
        };
        Ok(Flow::Ready(None))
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
            self.packet_time_base = time_base;
            self.opened = Some((Track { facts, time_base }, header));
            self.announce = true;
        }
        if !self.announce {
            self.phase = Phase::Frame(Cut::found(header));
            return Ok(Flow::Ready(None));
        }
        let offset = self.input.position();
        let mut start = offset;
        let mut phase = Phase::Frame(Cut::found(header));
        if let Some(len) = self.format.inspect_first(&header) {
            if let Flow::Wait(wait) = self.need(len, work, cancel)? {
                return Ok(Flow::Wait(wait));
            }
            let view = self.input.view();
            let frame = &view[..len.min(view.len())];
            let length = self.input.capabilities().length;
            if self.format.describes(frame, &header, offset, length) {
                start += len as u64;
                phase = Phase::Discard {
                    left: len as u64,
                    then: Then::Frame(0),
                };
            }
        }
        self.phase = phase;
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
        self.packet_time_base = time_base;
        self.opened = Some((Track { facts, time_base }, header));
        self.sequence_pending = false;
        self.phase = Phase::Frame(Cut::found(header));
        Ok(Event::Other(ReaderEvent::SequenceChanged))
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

impl<F: Format> triergon_core::source::InputReceiver for Reader<F> {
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
        self.format = F::new(self.input.cursor().budget(), &self.limits);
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
