//! A model of FFmpeg's buffered reader during the open of a QuickTime raw-video file, up to
//! the end of its walk over the top-level boxes.
//!
//! [`RootWalkTransportBuilder`] follows the reader from the sample entry through every box
//! after `moov` to the end of the file, counting the absolute seeks FFmpeg makes to skip
//! boxes, and keeps each possible buffer state. Source boxes and bytes are kept as they are.
use super::transport_window::{
    CAPACITY, CHILD_LIMIT, DISCARD_BOUND, Revisit, Window, expected, next_kind, small_plain,
    visual_entry,
};
use crate::{
    BuildStatus, Limits, Next,
    boxes::{BoxChildren, BoxHeader, BoxView},
    compat::mov::recovery::{DescriptionContext, DescriptionRecoveryTable},
    fields,
    reference_trace::mov::raw_video_transport::{
        EntryRevisit, ModeledInitialRead, ModeledOpenState,
    },
};
use std::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};
use triergon_core::{Budget, BudgetVec, Error, Result, WorkBudget};

/// Most top-level boxes of a modelled file: one window is kept per box walked.
const ROOT_LIMIT: usize = 64;
const CONSUMPTION_BOUNDS: &str = "root-walk transport metadata consumption bounds";
const PLAIN_ATOMS: &str = "root-walk transport requires bounded plain source atoms";
const RGB24_FIELDS: &str = "root-walk transport unreviewed RGB24 entry fields";

/// Selects the root-walk transport model; pass it to [`RootWalkTransportBuilder::new`].
#[derive(Clone, Copy, Debug)]
pub struct RootWalkTransportProfile;

/// Consecutive read fills and absolute seeks during open with fixed callback geometry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RootWalkAccess {
    /// Fill contiguously from the last physical position through this exclusive offset.
    ReadUntil(u64),
    /// Reset the physical position to this absolute byte offset.
    Seek(u64),
}

#[derive(Debug)]
struct FixedGeometry {
    rewind: Option<u64>,
    accesses: BudgetVec<RootWalkAccess>,
}

/// The buffer states FFmpeg's reader can be in after opening a QuickTime raw-video file
/// and walking its top-level boxes to the end, built by [`RootWalkTransportBuilder`].
///
/// Passed to [`DescriptionRecoveryTable::root_walk_packet_cursor`] or
/// [`InitialOperationJob`](crate::reference_trace::mov::operation::InitialOperationJob), it
/// decides whether a first packet past the physical end reaches end of file or fails.
#[derive(Debug)]
pub struct RootWalkTransportModel {
    ftyp: BoxView,
    movie: BoxView,
    table: BoxView,
    physical_length: u64,
    custom_read_maximum: usize,
    media: Range<u64>,
    open: ModeledOpenState,
    windows: [Window; 64],
    root_headers: [Option<BoxHeader>; ROOT_LIMIT],
    absolute_seek_min: u32,
    absolute_seek_max: u32,
    accesses: Option<BudgetVec<RootWalkAccess>>,
}
impl RootWalkTransportModel {
    pub(crate) fn context(&self) -> DescriptionContext {
        DescriptionContext {
            physical_length: self.physical_length,
            custom_read_maximum: self.custom_read_maximum,
        }
    }
    /// The buffer states when open returns.
    pub fn modeled_open_state(&self) -> ModeledOpenState {
        self.open
    }
    /// Payload range of the file's `mdat` box, in absolute file offsets.
    pub fn declared_media(&self) -> Range<u64> {
        self.media.clone()
    }
    /// Length of the source in bytes.
    pub fn physical_length(&self) -> u64 {
        self.physical_length
    }
    /// The `moov` box the model was built from.
    pub fn source_movie(&self) -> &BoxView {
        &self.movie
    }
    /// The `ftyp` box the model was built from.
    pub fn source_file_type(&self) -> &BoxView {
        &self.ftyp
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
        self.windows
            .iter()
            .take(self.open.possible_windows as usize)
            .any(|window| window.matches(source_position, ptr_offset, end_offset))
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
        let size = range.end.checked_sub(range.start)?;
        if size == 0 || size > 16 * 1024 * 1024 || range.start < self.physical_length {
            return None;
        }
        let quantum = u64::try_from(self.custom_read_maximum).ok()?.min(CAPACITY);
        let (mut least, mut most) = (u64::MAX, 0);
        for window in self
            .windows
            .iter()
            .take(self.open.possible_windows as usize)
        {
            if range.start < window.end || range.start.checked_sub(window.end)? > DISCARD_BOUND {
                return None;
            }
            let remaining = self.physical_length.checked_sub(window.end)?;
            let calls = remaining.checked_add(quantum - 1)? / quantum;
            least = least.min(calls);
            most = most.max(calls);
        }
        Some(ModeledInitialRead {
            possible_windows: self.open.possible_windows,
            positive_callback_calls_min: least,
            positive_callback_calls_max: most,
            terminal_callback_position: self.physical_length,
            terminal_callback_requested: CAPACITY as u32,
        })
    }
    pub(crate) fn require_binding(
        &self,
        raw: &BoxView,
        pool: &Budget,
        context: DescriptionContext,
        media: &[Range<u64>],
    ) -> Result<()> {
        if !self.table.bytes().belongs_to(pool) || !raw.bytes().belongs_to(pool) {
            return Err(Error::ForeignPool);
        }
        if self.table.header() != raw.header()
            || self.table.bytes().as_ref() != raw.bytes().as_ref()
            || context.physical_length != self.physical_length
            || context.custom_read_maximum != self.custom_read_maximum
            || media != [self.media.clone()]
        {
            return Err(Error::Unsupported(
                "root-walk transport source/configuration binding",
            ));
        }
        Ok(())
    }
}

impl Window {
    fn forward_skip(&mut self, target: u64, context: DescriptionContext) -> Result<bool> {
        if target < self.cursor || target > context.physical_length {
            return Err(Error::Unsupported(
                "root-walk transport symbolic source skip bounds",
            ));
        }
        if target > self.end && target.checked_sub(self.end).ok_or(Error::Overflow)? > DISCARD_BOUND
        {
            *self = Self::at(target);
            return Ok(true);
        }
        self.consume(target, context, CONSUMPTION_BOUNDS)?;
        Ok(false)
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
    ftyp: BoxView,
    movie: BoxView,
    table: BoxView,
    entry: BoxView,
    roots: &'a [BoxHeader],
    context: DescriptionContext,
    media: Range<u64>,
    root_at: usize,
    root_end: u64,
    root_kind: u8,
    level: u8,
    matched: usize,
    children: Option<BoxChildren>,
    next: Option<BoxView>,
    root_ready: bool,
    source_ready: bool,
    action: u8,
    window: Window,
    revisit: Revisit,
    ready: bool,
    failed: Option<Error>,
    next_anchor: u64,
    source_min: Option<u64>,
    source_max: u64,
    windows: u32,
    paths: [Window; 64],
    candidate: Option<Window>,
    tail_at: usize,
    tail_phase: u8,
    candidate_seeks: u32,
    seek_min: u32,
    seek_max: u32,
    logical_position: Option<u64>,
    fixed: Option<FixedGeometry>,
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
        _profile: RootWalkTransportProfile,
    ) -> Result<Self> {
        if roots.len() > ROOT_LIMIT {
            return Err(Error::Limit {
                requested: roots.len(),
                maximum: ROOT_LIMIT,
            });
        }
        if !ftyp.bytes().belongs_to(pool)
            || !movie.bytes().belongs_to(pool)
            || !table.raw().bytes().belongs_to(pool)
        {
            return Err(Error::ForeignPool);
        }
        let mut extents = roots.iter().filter(|header| header.kind == *b"mdat");
        let media = extents
            .next()
            .ok_or(Error::Unsupported(
                "root-walk transport missing source media",
            ))?
            .payload_range()?;
        if extents.next().is_some() {
            return Err(Error::Unsupported(
                "root-walk transport multiple media extents",
            ));
        }
        if context.physical_length > i64::MAX as u64
            || movie.header().end()?.is_none_or(|end| end > CAPACITY)
            || context.physical_length == 0
            || !matches!(context.custom_read_maximum, 1 | 2 | 3 | 4 | 7 | 64 | 65536)
            || media.start > media.end
            || media.end > context.physical_length
            || ftyp.header().kind != *b"ftyp"
            || ftyp.payload() != b"qt  \0\0\0\0qt  "
            || movie.header().kind != *b"moov"
            || table.descriptions().len() != 1
        {
            return Err(Error::Unsupported(
                "root-walk transport outside its bounded raw-video domain",
            ));
        }
        let entry = table.descriptions()[0].raw().clone();
        visual_entry(&entry, RGB24_FIELDS)?;
        Ok(Self {
            ftyp,
            movie,
            table: table.raw().clone(),
            entry,
            roots,
            context,
            media,
            root_at: 0,
            root_end: 0,
            root_kind: 0,
            level: 0,
            matched: 0,
            children: None,
            next: None,
            root_ready: false,
            source_ready: false,
            action: 0,
            window: Window::default(),
            revisit: Revisit::buffered(0),
            ready: false,
            failed: None,
            next_anchor: 0,
            source_min: None,
            source_max: 0,
            windows: 0,
            paths: [Window::default(); 64],
            candidate: None,
            tail_at: 0,
            tail_phase: 0,
            candidate_seeks: 0,
            seek_min: u32::MAX,
            seek_max: 0,
            logical_position: None,
            fixed: None,
        })
    }

    /// Fixes the sample-entry rewind callback before polling, so only one window is
    /// produced. `None` uses the entry offset if the revisit needs a callback. An
    /// explicit offset must be an admissible rewind anchor for the configured read size.
    pub fn with_fixed_rewind(mut self, offset: Option<u64>) -> Result<Self> {
        if self.root_at != 0 {
            return Err(Error::Invalid("root walk has started"));
        }
        let mut accesses = BudgetVec::new(self.table.bytes().budget());
        // Two records per root skip, two for the entry rewind, and the final fill.
        accesses.try_reserve_exact(2 * self.roots.len() + 3)?;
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
        if let Some(error) = self.failed {
            return Err(error);
        }
        let result = self.poll_inner(work, cancel);
        if let Err(error) = result
            && !matches!(error, Error::Backpressure { .. })
        {
            self.failed = Some(error);
            self.ready = false;
        }
        result
    }
    fn poll_inner(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<BuildStatus> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if self.ready {
                return Ok(BuildStatus::Ready);
            }
            if !self.root_ready {
                if self.root_at == self.roots.len() {
                    if self.root_kind != 3 || self.root_end != self.context.physical_length {
                        return Err(Error::Unsupported(
                            "root-walk transport incomplete source root carriage",
                        ));
                    }
                    self.root_ready = true;
                    self.children = Some(self.movie.children(
                        0,
                        Limits {
                            max_boxes: CHILD_LIMIT,
                            ..Limits::default()
                        },
                    )?);
                    continue;
                }
                if !work.try_charge(1) {
                    return Ok(BuildStatus::Yield);
                }
                let header = &self.roots[self.root_at];
                small_plain(header, self.context.physical_length, PLAIN_ATOMS)?;
                if header.start != self.root_end {
                    return Err(Error::Unsupported(
                        "root-walk transport discontinuous source root carriage",
                    ));
                }
                self.root_end = header
                    .end()?
                    .ok_or(Error::Unsupported("root-walk transport unknown root end"))?;
                if header.kind != *b"free" {
                    let wanted = [*b"ftyp", *b"moov", *b"mdat"]
                        .get(usize::from(self.root_kind))
                        .copied();
                    if wanted != Some(header.kind) {
                        return Err(Error::Unsupported(
                            "root-walk transport unreviewed source root order",
                        ));
                    }
                    if (self.root_kind == 0 && header != self.ftyp.header())
                        || (self.root_kind == 1 && header != self.movie.header())
                        || (self.root_kind == 2 && header.payload_range()? != self.media)
                    {
                        return Err(Error::Unsupported(
                            "root-walk transport metadata/root range binding",
                        ));
                    }
                    self.root_kind += 1;
                }
                self.root_at += 1;
                continue;
            }
            if !self.source_ready {
                let children = self.children.as_mut().ok_or(Error::Invalid(
                    "root-walk transport missing source iterator",
                ))?;
                match children.poll(work)? {
                    Next::Yield => return Ok(BuildStatus::Yield),
                    Next::Item(raw) => {
                        small_plain(raw.header(), self.context.physical_length, PLAIN_ATOMS)?;
                        if raw.header().kind == *b"free" && self.level != 5 {
                            continue;
                        }
                        if expected(self.level).get(self.matched) != Some(&raw.header().kind) {
                            return Err(Error::Unsupported(
                                "root-walk transport unreviewed metadata child order",
                            ));
                        }
                        if self.level == 2
                            && raw.header().kind == *b"hdlr"
                            && fields::fourcc(raw.payload(), 8)? != *b"vide"
                        {
                            return Err(Error::Unsupported(
                                "root-walk transport nonvisual source handler",
                            ));
                        }
                        if self.level == 3
                            && raw.header().kind == *b"dinf"
                            && raw.payload()
                                != b"\0\0\0\x1cdref\0\0\0\0\0\0\0\x01\0\0\0\x0curl \0\0\0\x01"
                        {
                            return Err(Error::Unsupported(
                                "root-walk transport unreviewed source data reference",
                            ));
                        }
                        if self.level == 3
                            && raw.header().kind == *b"stbl"
                            && (raw.header() != self.table.header()
                                || raw.bytes().as_ref() != self.table.bytes().as_ref())
                        {
                            return Err(Error::Unsupported(
                                "root-walk transport source table binding",
                            ));
                        }
                        if self.level == 4
                            && raw.header().kind == *b"stsd"
                            && (fields::u32_at(raw.payload(), 0)? != 0
                                || fields::u32_at(raw.payload(), 4)? != 1)
                        {
                            return Err(Error::Unsupported(
                                "root-walk transport unreviewed source catalogue",
                            ));
                        }
                        if self.level == 5
                            && (raw.header() != self.entry.header()
                                || raw.bytes().as_ref() != self.entry.bytes().as_ref())
                        {
                            return Err(Error::Unsupported(
                                "root-walk transport source entry binding",
                            ));
                        }
                        if raw.header().kind == next_kind(self.level) {
                            self.next = Some(raw);
                        }
                        self.matched += 1;
                    }
                    Next::End => {
                        if self.matched != expected(self.level).len() {
                            return Err(Error::Unsupported(
                                "root-walk transport incomplete metadata",
                            ));
                        }
                        if self.level == 5 {
                            self.source_ready = true;
                            self.children = None;
                            continue;
                        }
                        let next = self.next.take().ok_or(Error::Unsupported(
                            "root-walk transport missing metadata child",
                        ))?;
                        self.level += 1;
                        self.matched = 0;
                        self.children = Some(next.children(
                            if self.level == 5 { 8 } else { 0 },
                            Limits {
                                max_boxes: CHILD_LIMIT,
                                ..Limits::default()
                            },
                        )?);
                    }
                }
                continue;
            }
            if !work.try_charge(1) {
                return Ok(BuildStatus::Yield);
            }
            match self.action {
                0 => self.window.consume(
                    self.entry
                        .header()
                        .end()?
                        .ok_or(Error::Overflow)?
                        .checked_sub(2)
                        .ok_or(Error::Overflow)?,
                    self.context,
                    CONSUMPTION_BOUNDS,
                )?,
                1 => {
                    self.revisit = self.window.revisit_set(
                        self.entry.header().start,
                        "root-walk transport unreviewed forward entry revisit",
                    )?;
                    if let Some(fixed) = &mut self.fixed {
                        let anchor = fixed.rewind.unwrap_or(self.revisit.last_anchor);
                        if !(self.revisit.first_anchor..=self.revisit.last_anchor).contains(&anchor)
                            || (fixed.rewind.is_some()
                                && self.revisit.kind == EntryRevisit::Buffered)
                        {
                            return Err(Error::Invalid("rewind outside root-walk geometry"));
                        }
                        self.revisit.first_anchor = anchor;
                        self.revisit.last_anchor = anchor;
                        if self.revisit.kind != EntryRevisit::Buffered {
                            fixed
                                .accesses
                                .try_push(RootWalkAccess::ReadUntil(self.window.end))
                                .map_err(|refused| refused.error)?;
                            fixed
                                .accesses
                                .try_push(RootWalkAccess::Seek(anchor))
                                .map_err(|refused| refused.error)?;
                        }
                    }
                    self.next_anchor = self.revisit.first_anchor;
                }
                2 => {
                    let mut candidate = self.revisit.window_at(self.window, self.next_anchor);
                    candidate.consume(
                        self.movie.header().end()?.ok_or(Error::Overflow)?,
                        self.context,
                        CONSUMPTION_BOUNDS,
                    )?;
                    self.candidate = Some(candidate);
                    self.tail_at = 0;
                    self.tail_phase = 0;
                    self.candidate_seeks = 0;
                    self.action = 3;
                }
                3 => {
                    let movie_end = self.movie.header().end()?.ok_or(Error::Overflow)?;
                    // At most 16 headers. Each skipped metadata prefix header was
                    // already separately validated and paid during the root scan.
                    while self.tail_at < self.roots.len()
                        && self.roots[self.tail_at].end()?.ok_or(Error::Overflow)? <= movie_end
                    {
                        self.tail_at += 1;
                    }
                    let header = self.roots.get(self.tail_at).ok_or(Error::Unsupported(
                        "root-walk transport incomplete symbolic root walk",
                    ))?;
                    let payload = header.payload_range()?;
                    let candidate = self
                        .candidate
                        .as_mut()
                        .ok_or(Error::Invalid("root-walk transport missing symbolic path"))?;
                    match self.tail_phase {
                        0 => {
                            candidate.consume(payload.start, self.context, CONSUMPTION_BOUNDS)?;
                            self.tail_phase = 1;
                        }
                        1 => {
                            let size = payload
                                .end
                                .checked_sub(payload.start)
                                .ok_or(Error::Overflow)?;
                            let probe = if header.kind == *b"free" && size >= 8 {
                                size.min(16)
                            } else {
                                0
                            };
                            candidate.consume(
                                payload.start.checked_add(probe).ok_or(Error::Overflow)?,
                                self.context,
                                CONSUMPTION_BOUNDS,
                            )?;
                            self.tail_phase = 2;
                        }
                        2 => {
                            if payload.end == self.context.physical_length {
                                self.action = 4;
                            } else {
                                let previous_end = candidate.end;
                                if candidate.forward_skip(payload.end, self.context)? {
                                    if let Some(fixed) = &mut self.fixed {
                                        fixed
                                            .accesses
                                            .try_push(RootWalkAccess::ReadUntil(previous_end))
                                            .map_err(|refused| refused.error)?;
                                        fixed
                                            .accesses
                                            .try_push(RootWalkAccess::Seek(payload.end))
                                            .map_err(|refused| refused.error)?;
                                    }
                                    self.candidate_seeks = self
                                        .candidate_seeks
                                        .checked_add(1)
                                        .ok_or(Error::Overflow)?;
                                }
                                self.tail_at += 1;
                                self.tail_phase = 0;
                            }
                        }
                        _ => {
                            return Err(Error::Invalid(
                                "root-walk transport invalid symbolic atom phase",
                            ));
                        }
                    }
                }
                4 => {
                    let candidate = self
                        .candidate
                        .take()
                        .ok_or(Error::Invalid("root-walk transport missing completed path"))?;
                    if let Some(fixed) = &mut self.fixed {
                        fixed
                            .accesses
                            .try_push(RootWalkAccess::ReadUntil(candidate.end))
                            .map_err(|refused| refused.error)?;
                    }
                    if self.logical_position.is_some_and(|p| p != candidate.cursor) {
                        return Err(Error::Unsupported(
                            "root-walk transport path-dependent logical operation end",
                        ));
                    }
                    self.logical_position = Some(candidate.cursor);
                    self.source_min = Some(
                        self.source_min
                            .map_or(candidate.end, |v| v.min(candidate.end)),
                    );
                    self.source_max = self.source_max.max(candidate.end);
                    let slot = usize::try_from(self.windows).map_err(|_| Error::Overflow)?;
                    *self.paths.get_mut(slot).ok_or(Error::Limit {
                        requested: slot + 1,
                        maximum: 64,
                    })? = candidate;
                    self.windows = self.windows.checked_add(1).ok_or(Error::Overflow)?;
                    self.seek_min = self.seek_min.min(self.candidate_seeks);
                    self.seek_max = self.seek_max.max(self.candidate_seeks);
                    if self.next_anchor == self.revisit.last_anchor {
                        self.ready = true;
                    } else {
                        self.next_anchor =
                            self.next_anchor.checked_add(1).ok_or(Error::Overflow)?;
                        self.action = 2;
                    }
                }
                _ => return Err(Error::Invalid("root-walk transport invalid replay action")),
            }
            if self.action < 2 {
                self.action += 1;
            }
        }
    }
    /// Returns the model after [`poll`](Self::poll) returned `Ready`; `Error::Invalid`
    /// before then.
    pub fn finish(self) -> Result<RootWalkTransportModel> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        if !self.ready {
            return Err(Error::Invalid("root-walk transport builder not ready"));
        }
        Ok(RootWalkTransportModel {
            ftyp: self.ftyp,
            movie: self.movie,
            table: self.table,
            physical_length: self.context.physical_length,
            custom_read_maximum: self.context.custom_read_maximum,
            media: self.media.clone(),
            open: ModeledOpenState {
                source_position_min: self
                    .source_min
                    .ok_or(Error::Invalid("root-walk transport empty window set"))?,
                source_position_max: self.source_max,
                logical_position: self
                    .logical_position
                    .ok_or(Error::Invalid("root-walk transport missing logical end"))?,
                possible_windows: self.windows,
                entry_revisit: self.revisit.kind,
            },
            windows: self.paths,
            root_headers: std::array::from_fn(|i| self.roots.get(i).copied()),
            absolute_seek_min: self.seek_min,
            absolute_seek_max: self.seek_max,
            accesses: self.fixed.map(|fixed| fixed.accesses),
        })
    }
}
