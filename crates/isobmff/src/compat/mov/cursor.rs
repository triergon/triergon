//! The packet sequence of FFmpeg's MOV demuxer over all selected tracks.
//! `PacketCursor` checks every sample's byte range, then yields each packet with its
//! source sample, in the order the demuxer picks them across tracks. It reproduces
//! the demuxer's composition shift of regular tracks, its signed reading of fragment
//! composition offsets, its decode times for fragments without `tfdt`, and its
//! discard flag on fragment packets that decode no later than the packet before
//! their run. It reads no payload and keeps no per-sample array.
use crate::{
    CursorStatus, Next, Sample,
    compat::mov::{
        clocks::{MediaClock, SchedulingClock, composition_shift_rows},
        edit_list::{DurationBasis, EditCursor, EditLimits},
        view::PacketView,
    },
    fragment::FragmentIndex,
    interleave::{TrackSampleCursor, TrackSpans},
    movie::EditList,
    sample::require_range_within,
    table::SampleTable,
};
use std::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};
use triergon_core::{Budget, BudgetVec, Error, Result, Rounding, TickScale, TimeBase, WorkBudget};

mod plain;
mod range_seek;
mod slot;
mod source;
pub(crate) use plain::{PlainPrepare, PlainSource, PlainStart, PreviousSample, TrackResume};
pub use range_seek::RangeSeekJob;
use range_seek::SeekCheckpoints;
use slot::{EditSlot, Slot, SlotEdit};
pub(crate) use slot::{FragmentEdit, PreviousClock, fragment_media_start};
pub use source::{CompleteSource, EditPlans, FrontMedia, PacketSource, TrackSelection};
use source::{FrontBound, Source};

/// One track's parsed tables, as input to a packet cursor or a seek. Give tracks in
/// the order of their `trak` boxes in `moov`, the order in which the demuxer lists
/// streams; the caller pairs each table with its own track's fragments and edits.
#[derive(Clone, Copy, Debug)]
pub struct DemuxTrack<'a> {
    /// `track_ID` of the `tkhd` box; unique among the tracks given.
    pub track_id: u32,
    /// The track's regular sample table; empty for a track of fragments alone.
    pub table: &'a SampleTable,
    /// The track's fragments, in file order.
    pub fragments: &'a [FragmentIndex],
    /// The time base of the `mdhd` timescale.
    pub media_base: TimeBase,
    /// The edit list and the `mvhd` time base its segment durations count in;
    /// `None` without `edts`.
    pub edits: Option<(&'a EditList, TimeBase)>,
}
/// Where a track's packets resume: at a 0-based position in the track's packet
/// sequence, which is not a sample ordinal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResumePoint {
    /// `track_ID` of the track.
    pub track_id: u32,
    /// 0-based position of the first packet to yield among the track's packets.
    pub occurrence: u64,
}
/// Bounds on one packet cursor; exceeding one is `Error::Policy`.
#[derive(Clone, Copy, Debug)]
pub struct PacketLimits {
    /// Tracks in one cursor; never more than 64, whatever the value.
    pub max_tracks: usize,
    /// `mdat` extents the samples may lie in.
    pub max_media_extents: usize,
    /// Samples across the tracks' regular tables, and sample extents checked.
    pub max_source_samples: u64,
    /// Packets the cursor produces, counting those it skips to a resume point.
    pub max_occurrences: u64,
    /// Limits of each edited track's [`EditCursor`](crate::compat::mov::edits::EditCursor).
    pub edit: EditLimits,
}
impl Default for PacketLimits {
    fn default() -> Self {
        Self {
            max_tracks: 64,
            max_media_extents: 1_000_000,
            max_source_samples: 1_000_000,
            max_occurrences: 1_000_000,
            edit: EditLimits::default(),
        }
    }
}
impl PacketLimits {
    /// Checks the number of tracks, never more than 64, and of media extents.
    fn require_tracks(&self, tracks: usize, media: usize) -> Result<()> {
        if tracks > self.max_tracks.min(64) {
            return Err(Error::Policy("packet track count"));
        }
        if media > self.max_media_extents {
            return Err(Error::Policy("packet media extent count"));
        }
        Ok(())
    }
}
/// The edit that produced a packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EditIdentity {
    /// 1-based position of the packet among the track's edited packets; the sample
    /// ordinal under a fragment edit.
    pub sequence: u64,
    /// Index of the producing entry in the edit list: 1-based for a track with an edit list
    /// of its own, 0-based under an [`EncodedEditPlan`](crate::compat::mov::edits::EncodedEditPlan).
    pub edit_ordinal: u32,
    /// Whether the edit uses the source delta, a timestamp difference or an endpoint.
    pub duration_basis: DurationBasis,
}
/// Where a packet's decode time comes from. A derived time is never written back to
/// the source [`Sample`](crate::Sample), whose times stay unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockOrigin {
    /// The sample's own decode time, from the sample table or `tfdt`.
    SourceClock,
    /// A fragment sample without `tfdt`: the previous sample's decode time plus its
    /// duration.
    PredecessorEnd(PredecessorClock),
    /// Zero, for the first sample of a fragment-only track without `tfdt`, in a
    /// cursor over a [complete source](PacketSource::Complete).
    CompleteMediaStart,
    /// Zero, for the first sample of a fragment-only track without `tfdt`, read
    /// from the start of a forward-only input. It does not mean the input has
    /// reached its end.
    FrontSourceMediaStart,
}
/// How a [`ClockOrigin::PredecessorEnd`] decode time was derived. Times are media
/// ticks after any fragment edit offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PredecessorClock {
    /// 1-based ordinal of the previous sample.
    pub predecessor_sample: u64,
    /// Previous packet's decode time in media ticks, with any edit offset applied.
    pub predecessor_demux_dts_ticks: i128,
    /// Previous sample's decode delta in media ticks, added to the edited decode time.
    pub predecessor_duration_ticks: u32,
    /// Whether the previous sample's own source decode time is known.
    pub predecessor_source_dts_known: bool,
    /// The derived decode time: the previous packet's plus its delta.
    pub derived_dts_ticks: i128,
}
/// One packet a cursor yields: the source sample beside the packet FFmpeg's MOV
/// demuxer reports for it.
#[derive(Clone, Debug)]
pub struct PacketOccurrence {
    /// `track_ID` of the packet's track.
    pub track_id: u32,
    /// The source sample, unchanged.
    pub source: Sample,
    /// The packet the demuxer reports.
    pub demux: PacketView,
    /// The edit that produced the packet; `None` for an unedited track.
    pub edit: Option<EditIdentity>,
    /// Where the packet's decode time comes from.
    pub clock_origin: ClockOrigin,
    /// The track's stream clock.
    pub media_clock: MediaClock,
    /// The clock that placed the packet among the other tracks'.
    pub scheduling_clock: SchedulingClock,
}

pub(super) struct IndexedOccurrence<'a> {
    pub(super) packet: &'a PacketOccurrence,
    pub(super) source_run: Option<(usize, usize, u32)>,
}

/// Whether `contender` comes before `incumbent`, the best next packet so far in a
/// scan of the tracks in catalogue order, as FFmpeg's MOV demuxer picks packets on
/// a seekable input: by decode time when the two are more than one second apart,
/// otherwise by file offset. Ties, and heads without an exact microsecond clock,
/// keep the incumbent.
pub fn seekable_head_precedes(contender: &PacketOccurrence, incumbent: &PacketOccurrence) -> bool {
    match (contender.scheduling_clock, incumbent.scheduling_clock) {
        (
            SchedulingClock::ExactMicroseconds(contender_clock),
            SchedulingClock::ExactMicroseconds(incumbent_clock),
        ) => {
            let distance = (i128::from(contender_clock) - i128::from(incumbent_clock)).abs();
            if distance > 1_000_000 {
                contender_clock < incumbent_clock
            } else {
                contender.demux.source_range.start < incumbent.demux.source_range.start
            }
        }
        // Undefined/demux-overflow heads retain the incumbent catalogue slot.
        _ => false,
    }
}

#[derive(Clone, Copy, Debug)]
enum Phase {
    Media,
    Validate,
    Bounds,
    Clock,
    Initialize,
    CheckProjections,
    Fill,
    Select,
    End,
}

/// What a cursor checks over every packet before it can be rewound for playback.
#[derive(Clone, Copy, Debug)]
enum Check {
    /// Nothing: the cursor yields its packets.
    None,
    /// That every packet of each track in turn can be projected.
    Projections,
    /// The same, keeping the latest presentation end so far, in microseconds.
    Duration(i64),
    /// The latest presentation end over the packets in merged order.
    MergedDuration(i64),
}

#[derive(Debug, Default)]
#[cfg_attr(target_pointer_width = "64", repr(C))]
struct ExtentValidation<'a> {
    /// The track whose sample extents are being checked.
    spans: Option<TrackSpans<'a>>,
    /// Samples of a span outside one extent left to check one at a time.
    stepping: u64,
    low: usize,
    high: usize,
}

/// Yields the packets of the given tracks in the order FFmpeg's MOV demuxer emits
/// them, each a [`PacketOccurrence`]. Before the first packet it checks that every
/// sample of every track lies inside one `media` extent, so a range error is
/// reported before any unsupported clock or edit. It holds one packet per track,
/// charged to its budget, and its failures are sticky. Samples may lie at
/// decreasing file offsets; the caller reads each by its checked range.
#[derive(Debug)]
#[cfg_attr(target_pointer_width = "64", repr(C))]
pub struct PacketCursor<'a> {
    checking: Option<Range<u64>>,
    // Storing the schedule key with the best slot adds up to 0.115% seek instructions.
    best: Option<usize>,
    /// The slot whose head is the ready occurrence.
    ready: Option<usize>,
    source: Source,
    check: Check,
    slots: BudgetVec<Slot<'a>>,
    failed: Option<Error>,
    media: &'a [Range<u64>],
    source_tracks: usize,
    limits: PacketLimits,
    at: usize,
    previous_ordinal: u64,
    validated: u64,
    generated: u64,
    validation: ExtentValidation<'a>,
    duration_checkpoints: usize,
    /// The tracks that yield packets; every track once the others are dropped.
    selection: TrackSelection,
    checkpoints: SeekCheckpoints<'a>,
    /// The demux base of each of the first tracks in microseconds, for the
    /// scheduling clock and the checked duration of every packet; prepared on
    /// first use. Slots and their checkpoint copies stay as they are.
    micros: [Option<TickScale>; SCALED_TRACKS],
    row: u32,
    /// Whether the failure is a sample outside the media extents.
    range_failed: bool,
    phase: Phase,
}

/// How many tracks keep a prepared microsecond scale; later tracks convert
/// through [`TimeBase::rescale`] per packet.
const SCALED_TRACKS: usize = 4;

impl PacketCursor<'_> {
    /// Prepare track `at`'s demux base in microseconds, for the first
    /// [`SCALED_TRACKS`] tracks once they have a projected clock; read it from
    /// `micros`.
    fn prepare_micros(&mut self, at: usize) {
        if let Some(cached @ None) = self.micros.get_mut(at)
            && let Some(clock) = &self.slots.as_slice()[at].clock
        {
            *cached = Some(TickScale::new(clock.demux_base, TimeBase::MICROSECONDS));
        }
    }
}

impl<'a> PacketCursor<'a> {
    pub(crate) fn index_edit_offset(&self) -> i64 {
        self.slots.as_slice().first().map_or(0, Slot::seek_offset)
    }

    /// The first track's [composition shift](Slot::composition_shift), known once the
    /// cursor is prepared.
    pub(crate) fn index_composition_shift(&self) -> i64 {
        self.slots
            .as_slice()
            .first()
            .map_or(0, Slot::composition_shift)
    }

    /// A cursor over `tracks`, in the order of their `trak` boxes, as `source` describes
    /// them. The samples must lie in `media`: the absolute file offsets of the `mdat`
    /// payloads, ascending and not overlapping. `Error::Invalid` for a repeated track ID
    /// or edit plans that do not cover the tracks.
    pub fn with_source(
        budget: &Budget,
        tracks: &[DemuxTrack<'a>],
        media: &'a [Range<u64>],
        limits: PacketLimits,
        source: PacketSource<'a>,
    ) -> Result<Self> {
        let (state, plans, selection, defaults) = match source {
            PacketSource::Partial => (Source::Partial, None, TrackSelection::ALL, &[][..]),
            PacketSource::Complete(CompleteSource { edits, tracks }) => {
                (Source::Complete, edits, tracks, &[][..])
            }
            PacketSource::Front(front) => {
                let bound = Source::Front(front.bound(tracks, media)?);
                match front {
                    FrontMedia::Extents { defaults, .. } => {
                        (bound, None, TrackSelection::ALL, defaults)
                    }
                    FrontMedia::FirstMdat(_) => (bound, None, TrackSelection::ALL, &[][..]),
                    FrontMedia::Edited(plans) => (bound, Some(plans), TrackSelection::ALL, &[][..]),
                }
            }
        };
        let terminal = matches!(state, Source::Front(FrontBound::Terminal(_)));
        limits.require_tracks(
            tracks.len(),
            media.len().saturating_add(usize::from(terminal)),
        )?;
        selection.require_tracks(tracks.len())?;
        if plans.is_some_and(|plans| plans.len() != tracks.len()) {
            return Err(Error::Invalid("encoded edit track coverage"));
        }
        // At most 64 tracks: bound constructor work independently of input size.
        for (at, track) in tracks.iter().enumerate() {
            if tracks[..at]
                .iter()
                .any(|prior| prior.track_id == track.track_id)
            {
                return Err(Error::Invalid("duplicate track ID"));
            }
        }
        let regular_samples = tracks.iter().try_fold(0u64, |total, track| {
            total
                .checked_add(track.table.sample_count())
                .ok_or(Error::Overflow)
        })?;
        crate::require_count(
            regular_samples,
            limits.max_source_samples,
            "packet source sample count",
        )?;
        let mut slots = BudgetVec::new(budget);
        slots.try_reserve_exact(tracks.len())?;
        for (index, track) in tracks.iter().enumerate() {
            let mut slot = Slot::new(*track, selection.includes(index))?;
            slot.front_fragment = defaults
                .iter()
                .any(|entry| entry.track_id == track.track_id);
            slots.try_push(slot).map_err(|error| error.error)?;
        }
        let mut cursor = Self::from_slots(slots, media, limits, state);
        cursor.selection = selection;
        if let Some(plans) = plans {
            cursor.bind_encoded_edits(budget, plans)?;
        }
        Ok(cursor)
    }

    fn from_slots(
        slots: BudgetVec<Slot<'a>>,
        media: &'a [Range<u64>],
        limits: PacketLimits,
        source: Source,
    ) -> Self {
        Self {
            source_tracks: slots.len(),
            slots,
            media,
            limits,
            phase: Phase::Media,
            at: 0,
            row: 0,
            previous_ordinal: 0,
            validated: 0,
            generated: 0,
            checking: None,
            validation: ExtentValidation::default(),
            best: None,
            ready: None,
            failed: None,
            range_failed: false,
            source,
            check: Check::None,
            duration_checkpoints: 0,
            selection: TrackSelection::ALL,
            checkpoints: SeekCheckpoints::None,
            micros: [None; SCALED_TRACKS],
        }
    }
    /// The clock state of the track at catalogue position `at`, to carry on over
    /// later fragments. `Error::Invalid` unless this forward-only cursor has
    /// reached its end without failure and with no packet left untaken.
    pub fn front_track(&self, at: usize) -> Result<crate::compat::mov::front_movie::FrontTrack> {
        if !self.source.is_front()
            || !matches!(self.phase, Phase::End)
            || self.failed.is_some()
            || self.ready.is_some()
        {
            return Err(Error::Invalid("front index not exhausted"));
        }
        let slot = self
            .slots
            .as_slice()
            .get(at)
            .ok_or(Error::Invalid("front track"))?;
        Ok(crate::compat::mov::front_movie::FrontTrack::from_index(
            slot.track.track_id,
            slot.track.media_base,
            slot.clock()?,
            slot.previous_clock,
            slot.fragment_cto_minimum,
            slot.track.table.sample_count(),
            slot.fragment_edit(),
        ))
    }
    fn bind_encoded_edits(&mut self, budget: &Budget, plans: EditPlans<'a>) -> Result<()> {
        for (slot, plan) in self.slots.as_mut_slice().iter_mut().zip(plans) {
            if let Some(plan) = plan {
                if !plan.source_table().bytes().belongs_to(budget) {
                    return Err(Error::ForeignPool);
                }
                let Some((edits, movie_base)) = slot.track.edits else {
                    return Err(Error::Invalid("encoded edit plan without source edit"));
                };
                if !slot.track.fragments.is_empty()
                    || !plan.matches(slot.track.table, edits, slot.track.media_base, movie_base)
                {
                    return Err(Error::Invalid("encoded edit source association"));
                }
                slot.edit = SlotEdit::Encoded(plan);
            }
        }
        Ok(())
    }
    /// The skip-samples side data of the ready packet, as
    /// [`EncodedEditPlan::skip_samples`](crate::compat::mov::edits::EncodedEditPlan::skip_samples)
    /// gives it; `None` for a track without an encoded edit. `Error::Invalid` when
    /// no packet is ready.
    pub fn ready_encoded_skip(&self) -> Result<Option<[u8; 10]>> {
        let (slot, item) = self.ready_slot().ok_or(Error::Invalid(
            "encoded skip requires ready source occurrence",
        ))?;
        match slot.encoded_edit() {
            Some(plan) => plan.skip_samples(&item.source),
            None => Ok(None),
        }
    }
    /// How many samples' byte ranges the cursor has checked against `media`.
    pub fn validated_samples(&self) -> u64 {
        self.validated
    }

    /// Makes this fresh complete-source cursor check its sample ranges and project
    /// every packet of each track in turn, without merging tracks, and then end.
    /// Poll it to `End`, then [`rewind_at_end`](Self::rewind_at_end) for playback.
    /// `Error::Invalid` unless the cursor is a fresh, unresumed complete-source one.
    pub fn check_projections_before_replay(&mut self) -> Result<()> {
        if !self.source.is_complete()
            || !matches!(self.phase, Phase::Media)
            || self.at != 0
            || self
                .slots
                .as_slice()
                .iter()
                .any(|slot| slot.resume_remaining != 0)
        {
            return Err(Error::Invalid(
                "range check requires a fresh complete cursor",
            ));
        }
        self.check = Check::Projections;
        Ok(())
    }

    /// [`check_projections_before_replay`](Self::check_projections_before_replay)
    /// that also finds the latest packet presentation end, read with
    /// [`checked_duration_us`](Self::checked_duration_us); it does not depend on
    /// the order across tracks. With seek checkpoints enabled, it walks the packets
    /// in merged order instead where per-track checkpoints could pass their count
    /// limit or the budget.
    pub fn check_duration_before_replay(&mut self) -> Result<()> {
        self.check_projections_before_replay()?;
        self.check = Check::Duration(0);
        Ok(())
    }

    /// The latest packet presentation end (time plus duration) in microseconds,
    /// rounded to nearest, once the duration check has ended without failure;
    /// `None` before that or without the check.
    pub fn checked_duration_us(&self) -> Option<i64> {
        match self.check {
            Check::Duration(latest) | Check::MergedDuration(latest)
                if matches!(self.phase, Phase::End) && self.failed.is_none() =>
            {
                Some(latest)
            }
            _ => None,
        }
    }

    /// Starts each track at its [`ResumePoint`], one per yielded track: the packets
    /// before it are projected for their clock state but not yielded, count towards
    /// [`PacketLimits::max_occurrences`], and no payload is read. All sample ranges are
    /// still checked first. `Error::Invalid` for a missing, repeated or unknown track and
    /// once the cursor has started; polling fails with it at a track's end before its
    /// resume point.
    pub fn resume_at(mut self, starts: &[ResumePoint]) -> Result<Self> {
        if !matches!(self.phase, Phase::Media | Phase::Initialize) || self.at != 0 {
            return Err(Error::Invalid("resume positions need a fresh replay"));
        }
        let selection = self.selection;
        if starts.len() != selection.len(self.slots.len()) {
            return Err(Error::Invalid("resume track coverage"));
        }
        let skipped = starts.iter().try_fold(0u64, |sum, start| {
            sum.checked_add(start.occurrence).ok_or(Error::Overflow)
        })?;
        crate::require_count(
            skipped,
            self.limits.max_occurrences,
            "packet occurrence count",
        )?;
        if skipped != 0 {
            self.checkpoints.stop_recording();
        }
        for (i, start) in starts.iter().enumerate() {
            if starts[..i].iter().any(|p| p.track_id == start.track_id) {
                return Err(Error::Invalid("duplicate resume track"));
            }
            let slot = self
                .slots
                .as_mut_slice()
                .iter_mut()
                .enumerate()
                .find_map(|(index, slot)| {
                    (selection.includes(index) && slot.track.track_id == start.track_id)
                        .then_some(slot)
                })
                .ok_or(Error::Invalid("unknown resume track"))?;
            slot.resume_remaining = start.occurrence;
        }
        self.generated = skipped;
        Ok(self)
    }
    pub(super) fn indexed_occurrence(&self) -> Result<IndexedOccurrence<'_>> {
        let (slot, packet) = self
            .ready_slot()
            .ok_or(Error::Invalid("no ready occurrence"))?;
        let source_run = if packet.source.fragment_flags.is_some() {
            let (fragment, run) = slot.append_run.ok_or(Error::Invalid("source run absent"))?;
            let index = slot
                .track
                .fragments
                .get(fragment)
                .ok_or(Error::Invalid("source fragment absent"))?;
            Some((fragment, run, index.run_flags(run)?))
        } else {
            None
        };
        Ok(IndexedOccurrence { packet, source_run })
    }
    /// Borrows the selected packet after `CursorStatus::Ready`, until it is taken.
    pub fn occurrence(&self) -> Option<&PacketOccurrence> {
        self.ready_slot().map(|(_, occurrence)| occurrence)
    }

    fn ready_slot(&self) -> Option<(&Slot<'a>, &PacketOccurrence)> {
        let slot = self.slots.as_slice().get(self.ready?)?;
        Some((slot, slot.head.as_ref()?))
    }

    /// Drop the ready occurrence without moving it out of its slot.
    pub(crate) fn discard_occurrence(&mut self) {
        if let Some(at) = self.ready.take() {
            self.slots.as_mut_slice()[at].head = None;
        }
    }

    /// A new cursor over the same tracks from their first packets, reusing this
    /// cursor's checked sample ranges, clock setup and limits, and its seek
    /// checkpoints once recorded. `Error::Invalid` unless this complete-source
    /// cursor passed its checks without failure.
    pub fn fork_checked_replay(&self) -> Result<Self> {
        if !self.source.is_complete()
            || self.failed.is_some()
            || !matches!(
                self.phase,
                Phase::Initialize | Phase::Fill | Phase::Select | Phase::End
            )
        {
            return Err(Error::Invalid("replay needs complete checked tables"));
        }
        let mut replay = self.fork_checked_slots(self.slots.as_slice())?;
        replay.checkpoints = self.checkpoints.recorded();
        Ok(replay)
    }

    pub(crate) fn fork_index_track(&self, track_id: u32) -> Result<(Self, DemuxTrack<'a>)> {
        if !matches!(self.phase, Phase::End) || self.failed.is_some() || !self.source.is_complete()
        {
            return Err(Error::Invalid(
                "index replay requires complete sample tables",
            ));
        }
        let slot = self
            .slots
            .as_slice()
            .iter()
            .find(|slot| slot.track.track_id == track_id)
            .ok_or(Error::Invalid("index replay track is absent"))?;
        if slot.encoded_edit().is_some() {
            return Err(Error::Invalid("index replay requires a source track"));
        }
        Ok((
            self.fork_checked_slots(std::slice::from_ref(slot))?,
            slot.track,
        ))
    }

    fn fork_checked_slots(&self, checked_slots: &[Slot<'a>]) -> Result<Self> {
        let mut slots = BudgetVec::new(self.slots.budget());
        slots.try_reserve_exact(checked_slots.len())?;
        for checked in checked_slots {
            let mut slot = Slot::new(checked.track, true)?;
            if let Some(plan) = checked.encoded_edit() {
                slot.edit = SlotEdit::Encoded(plan);
            }
            slot.shift = checked.shift;
            slot.fragment_cto_minimum = checked.fragment_cto_minimum;
            slot.saw_fragment = checked.saw_fragment;
            slots.try_push(slot).map_err(|error| error.error)?;
        }
        let mut replay = Self::from_slots(slots, self.media, self.limits, Source::Complete);
        replay.source_tracks = self.source_tracks;
        replay.phase = Phase::Initialize;
        replay.validated = self.validated;
        Ok(replay)
    }

    /// Restarts the cursor from the first packets after a clean end, keeping its
    /// checked sample ranges and clock setup. It also ends a projection or duration
    /// check and stops recording seek checkpoints. `Error::Invalid` before a clean end.
    pub fn rewind_at_end(&mut self) -> Result<()> {
        if !matches!(self.phase, Phase::End) || self.failed.is_some() {
            return Err(Error::Invalid("occurrence rewind needs a clean end"));
        }
        for slot in self.slots.as_mut_slice() {
            slot.append_run = None;
            slot.discard_boundary = None;
            slot.previous_clock = None;
            slot.ended = false;
        }
        self.checkpoints.finish();
        self.check = Check::None;
        if let (Source::Front(FrontBound::InOrder { end }), [extent]) =
            (&mut self.source, self.media)
        {
            *end = extent.start;
        }
        self.at = 0;
        self.generated = 0;
        self.phase = Phase::Initialize;
        Ok(())
    }

    /// Takes the ready packet; `Error::Invalid` when none is ready.
    pub fn take_occurrence(&mut self) -> Result<PacketOccurrence> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        self.ready
            .take()
            .and_then(|at| self.slots.as_mut_slice()[at].head.take())
            .ok_or(Error::Invalid("no ready packet"))
    }
    /// Advances to the next packet across the tracks. `Yield` can also follow a
    /// sample that an encoded edit drops; poll again. `Error::Invalid` for a sample
    /// outside `media` or out of order; `Error::Unsupported` where a clock, edit or
    /// flag needs a rule of the demuxer that is not reproduced.
    pub fn poll(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<CursorStatus> {
        self.poll_until::<false>(work, cancel)
    }
    /// Runs the checks that precede the first packet: the sample ranges, the
    /// clocks and the edit setup. `Ready` once they have passed; the next
    /// [`poll`](Self::poll) produces packets.
    pub(crate) fn prepare(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<CursorStatus> {
        self.poll_until::<true>(work, cancel)
    }

    /// Polls; with `PREPARE`, only up to the first fill.
    fn poll_until<const PREPARE: bool>(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<CursorStatus> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        let result = self.poll_inner::<PREPARE>(work, cancel);
        if let Err(error) = result {
            self.failed = Some(error);
            self.ready = None;
        }
        result
    }
    // One loop over the phases: `Fill` and `Select` run per packet, and moving the setup
    // phases out of the loop changes their code.
    fn poll_inner<const PREPARE: bool>(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<CursorStatus> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if self.ready.is_some() {
                return Ok(CursorStatus::Ready);
            }
            match self.phase {
                Phase::Media => {
                    if self.at == self.media.len() {
                        self.at = 0;
                        self.phase = Phase::Validate;
                        continue;
                    }
                    if !work.try_charge(1) {
                        return Ok(CursorStatus::Yield);
                    }
                    let range = &self.media[self.at];
                    if range.start > range.end
                        || (self.at > 0 && self.media[self.at - 1].end > range.start)
                    {
                        return Err(Error::Invalid("media extents order/overlap"));
                    }
                    self.at += 1;
                }
                Phase::Validate => {
                    if self.at == self.slots.len() {
                        self.at = 0;
                        self.phase = Phase::Clock;
                        continue;
                    }
                    let slot = &mut self.slots.as_mut_slice()[self.at];
                    let spans = match &mut self.validation.spans {
                        Some(spans) => spans,
                        None => self
                            .validation
                            .spans
                            .insert(TrackSpans::new(slot.source()?)),
                    };
                    let before = *spans;
                    // A terminal mdat or a forward regular source checks every
                    // sample on its own, so its spans are one sample long.
                    let whole = self.validation.stepping == 0 && self.source.extents_hold_all();
                    let maximum = if whole { u64::MAX } else { 1 };
                    let span = match spans.poll(maximum, work) {
                        Err(error) => {
                            // A sample's range that overflows lies outside any extent.
                            self.range_failed = error == Error::Overflow;
                            return Err(error);
                        }
                        Ok(Next::Yield) => return Ok(CursorStatus::Yield),
                        Ok(Next::End) => {
                            if !work.try_charge(1) {
                                return Ok(CursorStatus::Yield);
                            }
                            if matches!(self.check, Check::Duration(_)) {
                                let points =
                                    range_seek::track_checkpoint_bound(slot, self.previous_ordinal);
                                self.duration_checkpoints =
                                    self.duration_checkpoints.saturating_add(points);
                            }
                            self.at += 1;
                            self.previous_ordinal = 0;
                            self.validation.spans = None;
                            self.validation.stepping = 0;
                            continue;
                        }
                        Ok(Next::Item(span)) => span,
                    };
                    if whole {
                        // A span that lies in one extent passes every sample's
                        // check at once. Any other is checked a sample at a time,
                        // which reports the first failure.
                        let fits = span.first > self.previous_ordinal
                            && self
                                .validated
                                .checked_add(span.count)
                                .is_some_and(|total| total <= self.limits.max_source_samples)
                            && work.try_charge(u64::from(
                                self.media.len().checked_ilog2().unwrap_or(0),
                            ))
                            && require_one_extent(self.media, &span.range).is_ok();
                        if !fits {
                            *spans = before;
                            self.validation.stepping = span.count;
                            continue;
                        }
                    }
                    if span.fragment {
                        slot.saw_fragment = true;
                        if let Some(minimum) = span.offset_minimum {
                            slot.fragment_cto_minimum =
                                slot.fragment_cto_minimum.min(i64::from(minimum));
                        }
                    }
                    if whole {
                        self.validated += span.count;
                        self.previous_ordinal = span.first + (span.count - 1);
                        continue;
                    }
                    self.validation.stepping = self.validation.stepping.saturating_sub(1);
                    let (ordinal, range) = (span.first, span.range);
                    self.validated = self.validated.checked_add(1).ok_or(Error::Overflow)?;
                    crate::require_count(
                        self.validated,
                        self.limits.max_source_samples,
                        "packet source sample count",
                    )?;
                    if ordinal <= self.previous_ordinal {
                        return Err(Error::Invalid("source ordinal order"));
                    }
                    self.previous_ordinal = ordinal;
                    // Reserve the full search and bounds check; a smaller grant uses the
                    // resumable search below.
                    let search = match self.media.len() {
                        1 => 2,
                        extents => u64::from(extents.checked_ilog2().unwrap_or(0)) + 3,
                    };
                    if !self.media.is_empty()
                        && self.source.extents_hold_all()
                        && work.try_charge(search)
                    {
                        if let Err(error) = require_one_extent(self.media, &range) {
                            self.range_failed = true;
                            return Err(error);
                        }
                        continue;
                    }
                    self.checking = Some(range);
                    self.validation.low = 0;
                    self.validation.high = self.media.len();
                    self.phase = Phase::Bounds;
                }
                Phase::Bounds => {
                    if !work.try_charge(1) {
                        return Ok(CursorStatus::Yield);
                    }
                    let range = self
                        .checking
                        .as_ref()
                        .ok_or(Error::Invalid("pending validation"))?;
                    if self.validation.low < self.validation.high {
                        let mid =
                            self.validation.low + (self.validation.high - self.validation.low) / 2;
                        if self.media[mid].start <= range.start {
                            self.validation.low = mid + 1;
                        } else {
                            self.validation.high = mid;
                        }
                    } else {
                        match self.source {
                            Source::Front(FrontBound::Terminal(tail))
                                if range.start >= tail.payload_start() =>
                            {
                                tail.require_range(range)?;
                            }
                            Source::Front(FrontBound::FirstMdat(first))
                                if first.can_defer(range) => {}
                            _ => {
                                let extents = &self.media[..self.validation.low];
                                if let Err(error) = require_last_extent(extents, range) {
                                    self.range_failed = true;
                                    return Err(error);
                                }
                            }
                        }
                        self.checking = None;
                        self.phase = Phase::Validate;
                    }
                }
                Phase::Clock => {
                    if self.at == self.slots.len() {
                        // The clock pass charged one unit for visiting each slot.
                        std::mem::take(&mut self.selection).retain(&mut self.slots);
                        self.at = 0;
                        self.phase = Phase::Initialize;
                        continue;
                    }
                    if !work.try_charge(1) {
                        return Ok(CursorStatus::Yield);
                    }
                    let slot = &mut self.slots.as_mut_slice()[self.at];
                    if self.selection.includes(self.at)
                        && let Some(runs) = slot
                            .track
                            .table
                            .composition_runs()
                            .filter(|runs| self.row < composition_shift_rows(runs.count))
                    {
                        // Signed for either `ctts` version; the source runs are unchanged.
                        let offset = runs.word(self.row, 4)?.cast_signed();
                        slot.shift = slot.shift.min(i64::from(offset));
                        self.row += 1;
                        continue;
                    }
                    self.at += 1;
                    self.row = 0;
                }
                Phase::Initialize => {
                    if self.at == self.slots.len() {
                        // Reserve optional restarts after initializing the required cursors.
                        self.initialize_range_seek_checkpoints();
                        if let Check::Duration(latest) = self.check
                            && self.checkpoints.recording()
                            && !range_seek::can_record_by_track(
                                self.duration_checkpoints,
                                self.slots.budget(),
                            )
                        {
                            self.check = Check::MergedDuration(latest);
                        }
                        self.at = 0;
                        self.phase = match self.check {
                            Check::Projections | Check::Duration(_) => Phase::CheckProjections,
                            Check::None | Check::MergedDuration(_) => Phase::Fill,
                        };
                        continue;
                    }
                    if !work.try_charge(1) {
                        return Ok(CursorStatus::Yield);
                    }
                    let budget = self.slots.budget().clone();
                    let slot = &mut self.slots.as_mut_slice()[self.at];
                    if slot.saw_fragment && slot.track.table.sample_count() != 0 {
                        return Err(Error::Unsupported("mixed regular and fragment clocks"));
                    }
                    if slot.encoded_edit().is_none()
                        && let Some((edits, movie_base)) = slot.track.edits
                    {
                        if (slot.saw_fragment && self.source.is_complete())
                            || (slot.front_fragment && slot.track.table.sample_count() == 0)
                        {
                            slot.edit = SlotEdit::Fragment(FragmentEdit::new(
                                edits,
                                movie_base,
                                slot.track.media_base,
                            )?);
                        } else if slot.saw_fragment {
                            return Err(Error::Unsupported(
                                "fragment edit needs a complete source",
                            ));
                        } else {
                            let cursor = EditCursor::new(
                                slot.track.table,
                                edits,
                                slot.track.media_base,
                                movie_base,
                                self.limits.edit,
                            )?;
                            // The checked replay keeps its edit cursor allocation.
                            if let SlotEdit::List(storage) = &mut slot.edit {
                                **storage = cursor;
                            } else {
                                slot.edit = SlotEdit::List(EditSlot::new(&budget, cursor)?);
                            }
                        }
                    }
                    slot.cursor = TrackSampleCursor::new(slot.source()?);
                    self.at += 1;
                }
                Phase::CheckProjections => {
                    if self.at == self.slots.len() {
                        self.phase = Phase::End;
                        continue;
                    }
                    let global_schedule = self.slots.len() > 1;
                    self.prepare_micros(self.at);
                    let micros = self.micros.get(self.at).and_then(Option::as_ref);
                    let slot = &mut self.slots.as_mut_slice()[self.at];
                    if slot.head.is_none() {
                        match slot.fill(work, &self.source, global_schedule, micros)? {
                            CursorStatus::Yield => return Ok(CursorStatus::Yield),
                            CursorStatus::Ready => {}
                            CursorStatus::End => {
                                if !work.try_charge(1) {
                                    return Ok(CursorStatus::Yield);
                                }
                                self.at += 1;
                                continue;
                            }
                        }
                    }
                    if !work.try_charge(1) {
                        return Ok(CursorStatus::Yield);
                    }
                    self.generated = self.generated.checked_add(1).ok_or(Error::Overflow)?;
                    crate::require_count(
                        self.generated,
                        self.limits.max_occurrences,
                        "packet occurrence count",
                    )?;
                    if let Check::Duration(duration) = &mut self.check {
                        // Returning the head from fill costs 1.72% on a regular seek.
                        let row = slot
                            .head
                            .as_ref()
                            .ok_or(Error::Invalid("missing projected packet"))?;
                        record_duration(duration, row, micros)?;
                    }
                    if self.checkpoints.recording() {
                        self.record_seek_checkpoint(self.at);
                    }
                    self.slots.as_mut_slice()[self.at].head = None;
                }
                Phase::Fill => {
                    if PREPARE {
                        return Ok(CursorStatus::Ready);
                    }
                    if self.at == self.slots.len() {
                        self.at = 0;
                        self.best = None;
                        self.phase = Phase::Select;
                        continue;
                    }
                    let global_schedule = self.slots.len() > 1;
                    if global_schedule {
                        self.prepare_micros(self.at);
                    }
                    let micros = self.micros.get(self.at).and_then(Option::as_ref);
                    let slot = &mut self.slots.as_mut_slice()[self.at];
                    if slot.ended {
                        if !work.try_charge(1) {
                            return Ok(CursorStatus::Yield);
                        }
                        self.at += 1;
                        continue;
                    }
                    if slot.head.is_some() {
                        if !work.try_charge(1) {
                            return Ok(CursorStatus::Yield);
                        }
                        if slot.resume_remaining != 0 {
                            slot.resume_remaining -= 1;
                            slot.head = None;
                            continue;
                        }
                        self.at += 1;
                        continue;
                    }
                    match slot.fill(work, &self.source, global_schedule, micros)? {
                        CursorStatus::Yield => return Ok(CursorStatus::Yield),
                        CursorStatus::End => {
                            if slot.resume_remaining != 0 {
                                return Err(Error::Invalid("resume position outside occurrences"));
                            }
                            slot.ended = true;
                        }
                        CursorStatus::Ready => {
                            // A lone track's next occurrence is the selection.
                            if !global_schedule && slot.resume_remaining == 0 {
                                self.at = 1;
                                self.best = Some(0);
                                self.phase = Phase::Select;
                            }
                            continue;
                        }
                    }
                    if !work.try_charge(1) {
                        return Ok(CursorStatus::Yield);
                    }
                    self.at += 1;
                }
                Phase::Select => {
                    if self.at == self.slots.len() {
                        let Some(best) = self.best else {
                            self.phase = Phase::End;
                            continue;
                        };
                        if !work.try_charge(1) {
                            return Ok(CursorStatus::Yield);
                        }
                        self.generated = self.generated.checked_add(1).ok_or(Error::Overflow)?;
                        crate::require_count(
                            self.generated,
                            self.limits.max_occurrences,
                            "packet occurrence count",
                        )?;
                        if self.checkpoints.recording() {
                            self.record_seek_checkpoint(best);
                        }
                        self.prepare_micros(best);
                        let micros = self.micros.get(best).and_then(Option::as_ref);
                        let slot = &mut self.slots.as_mut_slice()[best];
                        if let Source::Front(FrontBound::InOrder { end }) = &mut self.source
                            && let Some(packet) = &slot.head
                        {
                            if *end > packet.source.range.start {
                                return Err(Error::Unsupported(
                                    "forward encoded edits revisit media",
                                ));
                            }
                            *end = packet.source.range.end;
                        }
                        if let Check::MergedDuration(duration) = &mut self.check {
                            let row = slot
                                .head
                                .take()
                                .ok_or(Error::Invalid("missing projected packet"))?;
                            record_duration(duration, &row, micros)?;
                            self.at = 0;
                            self.phase = Phase::Fill;
                            continue;
                        }
                        // The occurrence stays in its slot until it is taken.
                        self.ready = slot.head.is_some().then_some(best);
                        self.at = 0;
                        self.phase = Phase::Fill;
                        continue;
                    }
                    let slots = self.slots.as_slice();
                    let mut incumbent = self
                        .best
                        .map(|best| {
                            slots[best]
                                .head
                                .as_ref()
                                .ok_or(Error::Invalid("selector head missing"))
                        })
                        .transpose()?;
                    while let Some(slot) = slots.get(self.at) {
                        if !work.try_charge(1) {
                            return Ok(CursorStatus::Yield);
                        }
                        if let Some(contender) = slot.head.as_ref() {
                            let prefer = incumbent.is_none_or(|best| {
                                if self.source.is_front() {
                                    contender.demux.source_range.start
                                        < best.demux.source_range.start
                                } else {
                                    seekable_head_precedes(contender, best)
                                }
                            });
                            if prefer {
                                self.best = Some(self.at);
                                incumbent = Some(contender);
                            }
                        }
                        self.at += 1;
                    }
                }
                Phase::End => return Ok(CursorStatus::End),
            }
        }
    }
}

/// Checks that `range` lies in the one of the ascending `media` extents that holds its
/// start.
// Out of line, as the compiler leaves it at its size: stated, so that the seek and the
// packet loop that call it do not change when it grows or shrinks past the inliner's limit.
#[inline(never)]
pub(super) fn require_one_extent(media: &[Range<u64>], range: &Range<u64>) -> Result<()> {
    let end = media.partition_point(|extent| extent.start <= range.start);
    require_last_extent(&media[..end], range)
}

/// Checks that `range` lies in the last of `extents`, those that start at or before it.
fn require_last_extent(extents: &[Range<u64>], range: &Range<u64>) -> Result<()> {
    let extent = extents
        .last()
        .ok_or(Error::Invalid("sample outside mdat"))?;
    require_range_within(range, extent.clone())
}

/// Raise `duration` to the end of `packet` in microseconds; `micros`, when
/// given, is the packet's demux base in microseconds.
fn record_duration(
    duration: &mut i64,
    packet: &PacketOccurrence,
    micros: Option<&TickScale>,
) -> Result<()> {
    if let Some(pts) = packet.demux.pts {
        let end = pts
            .checked_add(packet.demux.duration)
            .ok_or(Error::Overflow)?;
        let micros = match micros {
            Some(micros) => micros.rescale(end, Rounding::NearestAway)?,
            None => packet.media_clock.demux_base.rescale(
                end,
                TimeBase::MICROSECONDS,
                Rounding::NearestAway,
            )?,
        };
        *duration = (*duration).max(micros);
    }
    Ok(())
}

#[cfg(feature = "reference-trace")]
impl<'a> PacketCursor<'a> {
    pub(super) fn checked_index_inputs(&self) -> (&Budget, &'a [Range<u64>], PacketLimits) {
        (self.slots.budget(), self.media, self.limits)
    }
}

impl PacketCursor<'_> {
    /// Whether the cursor failed because a sample lies outside the media extents.
    pub(super) fn failed_range_validation(&self) -> bool {
        self.range_failed
    }
}
