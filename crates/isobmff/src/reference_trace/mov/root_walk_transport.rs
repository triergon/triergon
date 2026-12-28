//! A model of FFmpeg's buffered reader during the open of a QuickTime raw-video file, up to
//! the end of its walk over the top-level boxes.
//!
//! [`RootWalkTransportBuilder`] follows the reader from the sample entry through every box
//! after `moov` to the end of the file, counting the absolute seeks FFmpeg makes to skip
//! boxes, and keeps each possible buffer state. Source boxes and bytes are kept as they are.
use super::{
    modeled_open::{EntryRevisit, ModeledInitialRead, ModeledOpen, ModeledOpenState, OpenReplay},
    transport_window::{DISCARD_BOUND, WalkKind, Window},
};
use crate::{
    BuildStatus,
    boxes::{BoxHeader, BoxView},
    compat::mov::recovery::{DescriptionContext, DescriptionRecoveryTable},
};
use std::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};
use triergon_core::{Budget, BudgetVec, Error, Result, WorkBudget};

/// Most top-level boxes of a modelled file, whose headers the model keeps.
const ROOT_LIMIT: usize = 64;

/// Consecutive read fills and absolute seeks during open with fixed callback geometry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RootWalkAccess {
    /// Fill contiguously from the last physical position through this exclusive offset.
    ReadUntil(u64),
    /// Reset the physical position to this absolute byte offset.
    Seek(u64),
}

/// The one rewind offset to follow and the accesses it leads to.
#[derive(Debug)]
struct FixedGeometry {
    rewind: Option<u64>,
    accesses: BudgetVec<RootWalkAccess>,
}
impl FixedGeometry {
    fn push(&mut self, access: RootWalkAccess) -> Result<()> {
        self.accesses
            .try_push(access)
            .map_err(|refused| refused.error)
    }
}

/// The buffer states FFmpeg's reader can be in after opening a QuickTime raw-video file
/// and walking its top-level boxes to the end, built by [`RootWalkTransportBuilder`].
///
/// Passed to [`DescriptionRecoveryTable::root_walk_packet_cursor`] or
/// [`InitialOperationJob`](crate::reference_trace::mov::operation::InitialOperationJob), it
/// decides whether a first packet past the physical end reaches end of file or fails.
#[derive(Debug)]
pub struct RootWalkTransportModel {
    open: ModeledOpen,
    root_headers: [Option<BoxHeader>; ROOT_LIMIT],
    absolute_seek_min: u32,
    absolute_seek_max: u32,
    accesses: Option<BudgetVec<RootWalkAccess>>,
}
impl RootWalkTransportModel {
    pub(crate) fn open(&self) -> &ModeledOpen {
        &self.open
    }
    /// The buffer states when open returns.
    pub fn modeled_open_state(&self) -> ModeledOpenState {
        self.open.state
    }
    /// Payload range of the file's `mdat` box, in absolute file offsets.
    pub fn declared_media(&self) -> Range<u64> {
        self.open.media.clone()
    }
    /// Length of the source in bytes.
    pub fn physical_length(&self) -> u64 {
        self.open.context.physical_length
    }
    /// The `moov` box the model was built from.
    pub fn source_movie(&self) -> &BoxView {
        &self.open.movie
    }
    /// The `ftyp` box the model was built from.
    pub fn source_file_type(&self) -> &BoxView {
        &self.open.ftyp
    }
    /// The file's top-level box headers, in file order.
    pub fn source_root_headers(&self) -> impl Iterator<Item = &BoxHeader> {
        self.root_headers.iter().flatten()
    }
    /// Fewest and most absolute seeks FFmpeg's reader makes to skip boxes after `moov`,
    /// over the possible buffer states.
    pub fn modeled_absolute_seek_bounds(&self) -> (u32, u32) {
        (self.absolute_seek_min, self.absolute_seek_max)
    }
    /// Data reads and seeks in open order, starting at byte zero, when fixed geometry was
    /// supplied to the builder. File-length queries do not change the physical position.
    pub fn open_accesses(&self) -> Option<&[RootWalkAccess]> {
        self.accesses.as_ref().map(BudgetVec::as_slice)
    }
    /// Whether a buffer state FFmpeg reports after open is exactly one of the possible
    /// states. `source_position` is the absolute file offset just past the buffered bytes;
    /// `ptr_offset` and `end_offset` are the offsets of the read position and of the buffer
    /// end from the buffer start. No state is chosen among the possible ones.
    pub fn includes_open_window(
        &self,
        source_position: u64,
        ptr_offset: u64,
        end_offset: u64,
    ) -> bool {
        self.open
            .includes_window(source_position, ptr_offset, end_offset)
    }
    /// Whether FFmpeg reaches end of file, rather than seeking, when it reads a first packet
    /// at `range` (absolute file offsets): see [`initial_read_plan`](Self::initial_read_plan).
    /// The source range stays invalid either way.
    pub fn models_initial_eof(&self, range: Range<u64>) -> bool {
        self.initial_read_plan(range).is_some()
    }
    /// How FFmpeg's reader reaches end of file for a first packet at `range`, or `None`
    /// where the model does not apply. It applies to a packet of 1 byte to 16 MiB that
    /// starts at or past the physical end, at most 32768 bytes past the buffer end in every
    /// possible state, so that FFmpeg skips to it by reading and discarding.
    pub fn initial_read_plan(&self, range: Range<u64>) -> Option<ModeledInitialRead> {
        self.open.initial_read_plan(range)
    }
}

/// Builds a [`RootWalkTransportModel`] from a file's top-level box headers and movie
/// metadata.
///
/// It accepts the files
/// [`RawVideoTransportBuilder`](crate::reference_trace::mov::transport::RawVideoTransportBuilder)
/// accepts, and also files with `free` boxes after `mdat` or longer than 32768 bytes, as
/// long as `moov` ends within the first 32768. Source boxes stay views of their original
/// bytes, and the builder holds at most 64 buffer states.
#[derive(Debug)]
pub struct RootWalkTransportBuilder<'a> {
    open: OpenReplay<'a>,
    step: Step,
    seek_min: u32,
    seek_max: u32,
    fixed: Option<FixedGeometry>,
}
/// Where the reader stands after its return to the sample entry.
#[derive(Clone, Copy, Debug)]
enum Step {
    /// At the entry's start, before a fixed rewind picks the state.
    Entry,
    /// At the entry's start, in the next state.
    Movie,
    /// At the top-level box `at`, having made `seeks` absolute seeks.
    Root {
        window: Window,
        seeks: u32,
        at: usize,
        read: RootRead,
    },
    /// At the end of the file.
    End { window: Window, seeks: u32 },
}
/// What the reader does next at a top-level box.
#[derive(Clone, Copy, Debug)]
enum RootRead {
    Header,
    /// Looking at the first bytes of a `free` box.
    Probe,
    /// Skipping to the box's end.
    Skip,
}
impl<'a> RootWalkTransportBuilder<'a> {
    /// Starts a model of the file with these `ftyp` and `moov` boxes, `roots` its top-level
    /// box headers in file order and `table` its track's recovered sample table. Fails with
    /// `Error::Limit` for more than 64 top-level boxes, `Error::ForeignPool` when a box's
    /// bytes do not belong to `pool`, and `Error::Unsupported` for a `context` read size
    /// other than 1, 2, 3, 4, 7, 64 or 65536 bytes or a file outside the accepted set.
    pub fn new(
        ftyp: BoxView,
        movie: BoxView,
        roots: &'a [BoxHeader],
        table: &DescriptionRecoveryTable,
        pool: &Budget,
        context: DescriptionContext,
    ) -> Result<Self> {
        if roots.len() > ROOT_LIMIT {
            return Err(Error::Limit {
                requested: roots.len(),
                maximum: ROOT_LIMIT,
            });
        }
        let kind = WalkKind::AllRoots;
        Ok(Self {
            open: OpenReplay::new(kind, ftyp, movie, roots, table, pool, context)?,
            step: Step::Entry,
            seek_min: u32::MAX,
            seek_max: 0,
            fixed: None,
        })
    }

    /// Fixes the sample-entry rewind callback before polling, so only one window is
    /// produced. `None` uses the entry offset if the revisit needs a callback. An
    /// explicit offset must be an admissible rewind anchor for the configured read size.
    pub fn with_fixed_rewind(mut self, offset: Option<u64>) -> Result<Self> {
        if self.open.started() {
            return Err(Error::Invalid("root walk has started"));
        }
        let mut accesses = BudgetVec::new(self.open.table.bytes().budget());
        // Two records per root skip, two for the entry rewind, and the final fill.
        accesses.try_reserve_exact(2 * self.open.roots.len() + 3)?;
        self.fixed = Some(FixedGeometry {
            rewind: offset,
            accesses,
        });
        Ok(self)
    }

    /// Checks further box headers and metadata boxes, then follows the reader through the
    /// boxes after `moov` in each possible buffer state. Fails with `Error::Unsupported`
    /// where the file leaves the accepted set or the states end at different read positions.
    pub fn poll(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<BuildStatus> {
        self.open.healthy()?;
        let result = self.poll_inner(work, cancel);
        self.open.settle(result)
    }
    fn poll_inner(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<BuildStatus> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if self.open.is_complete() {
                return Ok(BuildStatus::Ready);
            }
            if self.open.poll_entry(work, cancel)? == BuildStatus::Yield {
                return Ok(BuildStatus::Yield);
            }
            if matches!(self.step, Step::Entry) {
                self.fix_rewind()?;
                self.step = Step::Movie;
            }
            if !work.try_charge(1) {
                return Ok(BuildStatus::Yield);
            }
            self.step = match self.step {
                Step::Entry | Step::Movie => {
                    let mut window = self.open.next_window();
                    let movie = self.open.movie.header();
                    self.open
                        .read(&mut window, movie.end()?.ok_or(Error::Overflow)?)?;
                    // The boxes were checked to be contiguous, with `moov` among them.
                    let before = self.open.roots.iter().take_while(|root| *root != movie);
                    Step::Root {
                        window,
                        seeks: 0,
                        at: before.count() + 1,
                        read: RootRead::Header,
                    }
                }
                Step::Root {
                    window,
                    seeks,
                    at,
                    read,
                } => self.read_root(window, seeks, at, read)?,
                Step::End { window, seeks } => {
                    if let Some(fixed) = &mut self.fixed {
                        fixed.push(RootWalkAccess::ReadUntil(window.end))?;
                    }
                    self.open.record(window)?;
                    self.seek_min = self.seek_min.min(seeks);
                    self.seek_max = self.seek_max.max(seeks);
                    Step::Movie
                }
            };
        }
    }
    /// Follows only the fixed rewind, when one was given, and notes its accesses.
    fn fix_rewind(&mut self) -> Result<()> {
        let Some(fixed) = &mut self.fixed else {
            return Ok(());
        };
        let revisit = self.open.revisit;
        let buffered = revisit.kind == EntryRevisit::Buffered;
        let anchor = fixed.rewind.unwrap_or(revisit.last_anchor);
        if !(revisit.first_anchor..=revisit.last_anchor).contains(&anchor)
            || (fixed.rewind.is_some() && buffered)
        {
            return Err(Error::Invalid("rewind outside root-walk geometry"));
        }
        if !buffered {
            fixed.push(RootWalkAccess::ReadUntil(self.open.seed.end))?;
            fixed.push(RootWalkAccess::Seek(anchor))?;
        }
        self.open.fix_anchor(anchor);
        Ok(())
    }
    /// Takes one step through the top-level box `at`.
    fn read_root(
        &mut self,
        mut window: Window,
        mut seeks: u32,
        mut at: usize,
        read: RootRead,
    ) -> Result<Step> {
        let header = self.open.roots.get(at).ok_or(Error::Unsupported(
            "root-walk transport incomplete symbolic root walk",
        ))?;
        let payload = header.payload_range()?;
        let read = match read {
            RootRead::Header => {
                self.open.read(&mut window, payload.start)?;
                RootRead::Probe
            }
            RootRead::Probe => {
                let size = payload
                    .end
                    .checked_sub(payload.start)
                    .ok_or(Error::Overflow)?;
                let probe = if header.kind == *b"free" && size >= 8 {
                    size.min(16)
                } else {
                    0
                };
                let target = payload.start.checked_add(probe).ok_or(Error::Overflow)?;
                self.open.read(&mut window, target)?;
                RootRead::Skip
            }
            RootRead::Skip if payload.end == self.open.context.physical_length => {
                return Ok(Step::End { window, seeks });
            }
            RootRead::Skip => {
                let previous_end = window.end;
                if self.skip(&mut window, payload.end)? {
                    if let Some(fixed) = &mut self.fixed {
                        fixed.push(RootWalkAccess::ReadUntil(previous_end))?;
                        fixed.push(RootWalkAccess::Seek(payload.end))?;
                    }
                    seeks = seeks.checked_add(1).ok_or(Error::Overflow)?;
                }
                at += 1;
                RootRead::Header
            }
        };
        Ok(Step::Root {
            window,
            seeks,
            at,
            read,
        })
    }
    /// Moves `window` forward to `target`: by reading, or, past the bytes the reader
    /// discards, by an absolute seek. Returns whether it seeks.
    fn skip(&self, window: &mut Window, target: u64) -> Result<bool> {
        if target < window.cursor || target > self.open.context.physical_length {
            return Err(Error::Unsupported(
                "root-walk transport symbolic source skip bounds",
            ));
        }
        if target.saturating_sub(window.end) > DISCARD_BOUND {
            *window = Window::at(target);
            return Ok(true);
        }
        self.open.read(window, target)?;
        Ok(false)
    }
    /// Returns the model after [`poll`](Self::poll) returned `Ready`; `Error::Invalid`
    /// before then.
    pub fn finish(self) -> Result<RootWalkTransportModel> {
        let roots = self.open.roots;
        Ok(RootWalkTransportModel {
            open: self.open.finish()?,
            root_headers: std::array::from_fn(|i| roots.get(i).copied()),
            absolute_seek_min: self.seek_min,
            absolute_seek_max: self.seek_max,
            accesses: self.fixed.map(|fixed| fixed.accesses),
        })
    }
}
