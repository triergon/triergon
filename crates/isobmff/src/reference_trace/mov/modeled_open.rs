//! The part of FFmpeg's open that both transport models follow, and the buffer states it
//! ends in.
//!
//! [`OpenReplay`] checks the file's boxes, reads the sample entry and returns to its start;
//! a model then follows each buffer state to where open returns and records it.
//! [`ModeledOpen`] holds the recorded states with the file and read size they are for.
use super::transport_window::{
    CAPACITY, CHILD_LIMIT, Revisit, SourceWalk, WalkKind, WalkSource, Window, initial_read_plan,
    reason, refusal, visual_entry,
};
use crate::{
    BuildStatus,
    boxes::{BoxHeader, BoxView},
    compat::mov::recovery::{DescriptionContext, DescriptionRecoveryTable},
};
use std::{ops::Range, sync::atomic::AtomicBool};
use triergon_core::{Budget, Error, Result, WorkBudget};

/// Most buffer states a model keeps. The accepted read sizes leave at most one per byte of
/// a 64-byte read.
const WINDOW_LIMIT: usize = 64;

/// How FFmpeg's reader returns to the start of the sample entry after reading the entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryRevisit {
    /// The entry start is still in the buffer; the revisit reads nothing.
    Buffered,
    /// The entry start lies at least the buffered length before the buffer; the reader
    /// refills from the entry start.
    DirectCallback,
    /// The entry start lies less than the buffered length before the buffer. The refill
    /// can start anywhere from that length before the buffer to the entry start, and the
    /// model keeps every such start.
    OneWindowCallbackSet,
}

/// The buffer states FFmpeg's reader can be in when open returns. It is a model, not a
/// record of FFmpeg's reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModeledOpenState {
    /// Least absolute file offset just past the buffered bytes, over the possible states.
    pub source_position_min: u64,
    /// Greatest absolute file offset just past the buffered bytes, over the possible states.
    pub source_position_max: u64,
    /// Absolute file offset of the next byte the reader returns; the same in every state.
    pub logical_position: u64,
    /// Number of possible buffer states, from 1 to 64.
    pub possible_windows: u32,
    /// How the reader returned to the start of the sample entry during open.
    pub entry_revisit: EntryRevisit,
}

/// How FFmpeg's reader reaches end of file for a first packet that starts at or past the
/// physical end of the source.
///
/// In every possible buffer state the reader skips forward by reading and discarding the
/// rest of the source, through callback calls that each return bytes, and the next call,
/// at the physical end, returns end of file. No packet bytes are produced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModeledInitialRead {
    pub(crate) possible_windows: u32,
    /// Fewest callback calls returning bytes before the call that returns end of file, over
    /// the possible buffer states.
    pub positive_callback_calls_min: u64,
    /// Most callback calls returning bytes before the call that returns end of file, over
    /// the possible buffer states.
    pub positive_callback_calls_max: u64,
    /// Absolute file offset of the call that returns end of file: the physical length of
    /// the source.
    pub terminal_callback_position: u64,
    pub(crate) terminal_callback_requested: u32,
}

/// The buffer states a transport model ends in, with the file and read size they are for.
#[derive(Debug)]
pub(crate) struct ModeledOpen {
    kind: WalkKind,
    pub(super) ftyp: BoxView,
    pub(super) movie: BoxView,
    table: BoxView,
    pub(super) media: Range<u64>,
    pub(crate) context: DescriptionContext,
    pub(super) state: ModeledOpenState,
    /// The first [`ModeledOpenState::possible_windows`] are the possible states.
    windows: [Window; WINDOW_LIMIT],
}
impl ModeledOpen {
    fn windows(&self) -> &[Window] {
        &self.windows[..self.state.possible_windows as usize]
    }
    /// Whether one of the states has this source position and these offsets from its
    /// buffer start.
    pub(super) fn includes_window(
        &self,
        source_position: u64,
        ptr_offset: u64,
        end_offset: u64,
    ) -> bool {
        self.windows()
            .iter()
            .any(|window| window.matches(source_position, ptr_offset, end_offset))
    }
    /// How FFmpeg's reader reaches end of file for a first packet at `range`, or `None`
    /// where the model does not apply. It applies to a packet of 1 byte to 16 MiB that
    /// starts at or past the physical end, at most 32768 bytes past the buffer end in every
    /// possible state, so that FFmpeg skips to it by reading and discarding.
    pub(crate) fn initial_read_plan(&self, range: Range<u64>) -> Option<ModeledInitialRead> {
        initial_read_plan(self.context, range, self.windows())
    }
    /// Checks that the model was built from the table `raw` and `media`, in `pool`.
    pub(crate) fn require_binding(
        &self,
        raw: &BoxView,
        pool: &Budget,
        media: &[Range<u64>],
    ) -> Result<()> {
        if !self.table.bytes().belongs_to(pool) || !raw.bytes().belongs_to(pool) {
            return Err(Error::ForeignPool);
        }
        if self.table.header() != raw.header()
            || self.table.bytes().as_ref() != raw.bytes().as_ref()
            || media != [self.media.clone()]
        {
            return Err(refusal!(self.kind, "source/configuration binding"));
        }
        Ok(())
    }
}

/// What the reader does next on its way to the sample entry's start.
#[derive(Clone, Copy, Debug)]
enum EntryStep {
    /// Reading up to the last field of the entry.
    Read,
    /// Going back to the entry's start.
    Return,
    /// Back at the start, in any of the states of the revisit.
    Returned,
}

/// Follows FFmpeg's reader to its return to the sample entry, then collects the states a
/// model ends in.
#[derive(Debug)]
pub(super) struct OpenReplay<'a> {
    kind: WalkKind,
    ftyp: BoxView,
    pub(super) movie: BoxView,
    pub(super) table: BoxView,
    entry: BoxView,
    pub(super) roots: &'a [BoxHeader],
    pub(super) context: DescriptionContext,
    pub(super) media: Range<u64>,
    walk: SourceWalk,
    step: EntryStep,
    /// The buffer after reading the entry, moved to the entry's start when it still holds it.
    pub(super) seed: Window,
    pub(super) revisit: Revisit,
    /// The refill start of the next state, from the revisit's first to its last.
    next_anchor: u64,
    source_min: u64,
    source_max: u64,
    logical_position: Option<u64>,
    windows: [Window; WINDOW_LIMIT],
    recorded: usize,
    complete: bool,
    failed: Option<Error>,
}
impl<'a> OpenReplay<'a> {
    pub(super) fn new(
        kind: WalkKind,
        ftyp: BoxView,
        movie: BoxView,
        roots: &'a [BoxHeader],
        table: &DescriptionRecoveryTable,
        pool: &Budget,
        context: DescriptionContext,
    ) -> Result<Self> {
        if !ftyp.bytes().belongs_to(pool)
            || !movie.bytes().belongs_to(pool)
            || !table.raw().bytes().belongs_to(pool)
        {
            return Err(Error::ForeignPool);
        }
        let length = context.physical_length;
        let (media, fits) = match kind {
            WalkKind::TerminalMedia => {
                let media = roots
                    .last()
                    .filter(|header| header.kind == *b"mdat")
                    .ok_or(refusal!(kind, "media is not terminal"))?
                    .payload_range()?;
                let fits = length <= CAPACITY
                    && media.end == length
                    && roots.len() <= CHILD_LIMIT as usize;
                (media, fits)
            }
            WalkKind::AllRoots => {
                let mut extents = roots.iter().filter(|header| header.kind == *b"mdat");
                let media = extents
                    .next()
                    .ok_or(refusal!(kind, "missing source media"))?
                    .payload_range()?;
                if extents.next().is_some() {
                    return Err(refusal!(kind, "multiple media extents"));
                }
                let fits = i64::try_from(length).is_ok()
                    && media.end <= length
                    && movie.header().end()?.is_some_and(|end| end <= CAPACITY);
                (media, fits)
            }
        };
        let [description] = table.descriptions() else {
            return Err(Self::outside_domain(kind));
        };
        if !fits
            || length == 0
            || !matches!(context.custom_read_maximum, 1 | 2 | 3 | 4 | 7 | 64 | 65536)
            || media.start > media.end
            || ftyp.header().kind != *b"ftyp"
            || ftyp.payload() != b"qt  \0\0\0\0qt  "
            || movie.header().kind != *b"moov"
        {
            return Err(Self::outside_domain(kind));
        }
        let entry = description.raw().clone();
        visual_entry(&entry, reason!(kind, "unreviewed RGB24 entry fields"))?;
        Ok(Self {
            kind,
            ftyp,
            movie,
            table: table.raw().clone(),
            entry,
            roots,
            context,
            media,
            walk: SourceWalk::new(),
            step: EntryStep::Read,
            seed: Window::default(),
            revisit: Revisit::buffered(0),
            next_anchor: 0,
            source_min: u64::MAX,
            source_max: 0,
            logical_position: None,
            windows: [Window::default(); WINDOW_LIMIT],
            recorded: 0,
            complete: false,
            failed: None,
        })
    }
    fn outside_domain(kind: WalkKind) -> Error {
        Error::Unsupported(match kind {
            WalkKind::TerminalMedia => "raw-video transport outside its small domain",
            WalkKind::AllRoots => "root-walk transport outside its bounded raw-video domain",
        })
    }
    /// Whether any box has been checked.
    pub(super) fn started(&self) -> bool {
        self.walk.started()
    }
    /// The failure every later call reports.
    pub(super) fn healthy(&self) -> Result<()> {
        self.failed.map_or(Ok(()), Err)
    }
    /// Keeps a failure of `result`, other than backpressure, for every later call.
    pub(super) fn settle(&mut self, result: Result<BuildStatus>) -> Result<BuildStatus> {
        if let Err(error) = result
            && !matches!(error, Error::Backpressure { .. })
        {
            self.failed = Some(error);
        }
        result
    }
    /// Whether every state has been recorded.
    pub(super) fn is_complete(&self) -> bool {
        self.complete
    }
    /// Checks the file's boxes, then follows the reader through the sample entry and back
    /// to its start. `Ready` once [`next_window`](Self::next_window) has a state.
    pub(super) fn poll_entry(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStatus> {
        let source = WalkSource {
            ftyp: &self.ftyp,
            movie: &self.movie,
            table: &self.table,
            entry: &self.entry,
            roots: self.roots,
            physical_length: self.context.physical_length,
            media: &self.media,
        };
        if self.walk.poll(self.kind, source, work, cancel)? == BuildStatus::Yield {
            return Ok(BuildStatus::Yield);
        }
        loop {
            if matches!(self.step, EntryStep::Returned) {
                return Ok(BuildStatus::Ready);
            }
            if !work.try_charge(1) {
                return Ok(BuildStatus::Yield);
            }
            if matches!(self.step, EntryStep::Read) {
                let end = self.entry.header().end()?.ok_or(Error::Overflow)?;
                let mut seed = self.seed;
                self.read(&mut seed, end.checked_sub(2).ok_or(Error::Overflow)?)?;
                self.seed = seed;
                self.step = EntryStep::Return;
            } else {
                self.revisit = self.seed.revisit_set(
                    self.entry.header().start,
                    reason!(self.kind, "unreviewed forward entry revisit"),
                )?;
                self.next_anchor = self.revisit.first_anchor;
                self.step = EntryStep::Returned;
            }
        }
    }
    /// Keeps only the state whose refill starts at `anchor`.
    pub(super) fn fix_anchor(&mut self, anchor: u64) {
        self.revisit.first_anchor = anchor;
        self.revisit.last_anchor = anchor;
        self.next_anchor = anchor;
    }
    /// Reads `window` forward to the absolute offset `target`.
    pub(super) fn read(&self, window: &mut Window, target: u64) -> Result<()> {
        window.consume(
            target,
            self.context,
            reason!(self.kind, "metadata consumption bounds"),
        )
    }
    /// The next state at the sample entry's start.
    pub(super) fn next_window(&self) -> Window {
        self.revisit.window_at(self.seed, self.next_anchor)
    }
    /// Records `window`, in which open returns from [`next_window`](Self::next_window).
    pub(super) fn record(&mut self, window: Window) -> Result<()> {
        if self
            .logical_position
            .is_some_and(|position| position != window.cursor)
        {
            return Err(refusal!(self.kind, "path-dependent logical operation end"));
        }
        self.logical_position = Some(window.cursor);
        self.source_min = self.source_min.min(window.end);
        self.source_max = self.source_max.max(window.end);
        *self
            .windows
            .get_mut(self.recorded)
            .ok_or(refusal!(self.kind, "window count"))? = window;
        self.recorded += 1;
        if self.next_anchor == self.revisit.last_anchor {
            self.complete = true;
        } else {
            self.next_anchor = self.next_anchor.checked_add(1).ok_or(Error::Overflow)?;
        }
        Ok(())
    }
    /// The recorded states; `Error::Invalid` before all of them are.
    pub(super) fn finish(self) -> Result<ModeledOpen> {
        self.healthy()?;
        let Some(logical_position) = self.logical_position.filter(|_| self.complete) else {
            return Err(Error::Invalid(reason!(self.kind, "builder not ready")));
        };
        Ok(ModeledOpen {
            kind: self.kind,
            ftyp: self.ftyp,
            movie: self.movie,
            table: self.table,
            media: self.media,
            context: self.context,
            state: ModeledOpenState {
                source_position_min: self.source_min,
                source_position_max: self.source_max,
                logical_position,
                possible_windows: self.recorded as u32,
                entry_revisit: self.revisit.kind,
            },
            windows: self.windows,
        })
    }
}
