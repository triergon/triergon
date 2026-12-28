//! Seeks from restart points recorded while a packet cursor checks its tracks. The
//! cursor keeps a copy of a track's packet state every 8192 packets, and at a few
//! nearer points for short tracks and fragment starts; `RangeSeekJob` replays from
//! the nearest one instead of from the first packet.
use super::{PacketCursor, PacketOccurrence, Phase, Slot, Source};
use crate::{
    BuildStatus, CursorStatus,
    compat::mov::{
        clocks::SchedulingClock,
        encoded_edits::EncodedEditPlan,
        index::{IndexEntry, MAXIMUM_INDEX_SIZE, SeekLanding, SeekLimits},
    },
    seek::OpusRecoverySeek,
};
use std::{
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use triergon_core::{Budget, BudgetVec, Error, Reservation, Result, Rounding, WorkBudget};

const CHECKPOINT_INTERVAL: u64 = 8192;
const SHORT_CHECKPOINT_INTERVAL: u64 = 32;
const MAX_SHORT_CHECKPOINTS_PER_TRACK: usize = 4;
const MAX_FRAGMENT_CHECKPOINTS_PER_TRACK: usize = 8;
const MAX_CHECKPOINTS: usize = 256;
const EXTRA_CHECKPOINT_LIMIT: usize = MAX_CHECKPOINTS / 2;

pub(super) fn can_record_by_track(points: usize, budget: &Budget) -> bool {
    // A growing vector keeps its old allocation until the new one is charged.
    // Allow for spare capacity and that overlap so early extras cannot crowd
    // out another track's first restart.
    const SLOTS_PER_POINT: usize = 4;
    points <= EXTRA_CHECKPOINT_LIMIT
        && points * SLOTS_PER_POINT * size_of::<Checkpoint<'_>>() <= budget.available()
}

pub(super) fn track_checkpoint_bound(slot: &Slot<'_>, last_source_ordinal: u64) -> usize {
    // The first periodic point is at zero. Fragment extras stop at eight
    // total points per track, and regular short points stop at four.
    let extra = if slot.saw_fragment {
        MAX_FRAGMENT_CHECKPOINTS_PER_TRACK - 1
    } else if slot.track.edits.is_none() || slot.encoded_edit().is_some() {
        MAX_SHORT_CHECKPOINTS_PER_TRACK - 1
    } else {
        // An edited regular track can repeat source samples.
        return usize::MAX;
    };
    // Validation checked increasing ordinals, so the final ordinal bounds
    // the number of source samples even when an index starts partway through.
    usize::try_from(last_source_ordinal.div_ceil(CHECKPOINT_INTERVAL))
        .unwrap_or(usize::MAX)
        .saturating_add(extra)
}

#[derive(Debug)]
struct Checkpoint<'a> {
    ordinal: u64,
    timestamp: i64,
    previous_sync: Option<u64>,
    slot: Slot<'a>,
}

impl Checkpoint<'_> {
    fn try_clone(&self) -> Result<Self> {
        Ok(Self {
            ordinal: self.ordinal,
            timestamp: self.timestamp,
            previous_sync: self.previous_sync,
            slot: self.slot.try_clone()?,
        })
    }
}

#[derive(Debug)]
struct Track<'a> {
    points: BudgetVec<Checkpoint<'a>>,
    previous: Option<i64>,
    previous_sync: Option<u64>,
    entries: u64,
}

#[derive(Debug)]
pub(super) struct Checkpoints<'a> {
    tracks: BudgetVec<Track<'a>>,
    total: u64,
    stored: usize,
    use_spare_capacity: bool,
    _charge: Reservation,
}

impl<'a> Checkpoints<'a> {
    fn new(budget: &Budget, tracks: &[Slot<'a>]) -> Result<Self> {
        let use_spare_capacity = tracks.iter().all(|slot| {
            slot.track.table.sample_count() <= CHECKPOINT_INTERVAL
                && (slot.track.edits.is_none() || slot.encoded_edit().is_some())
        });
        let charge = budget.reserve(size_of::<Self>() + 2 * size_of::<usize>())?;
        let mut slots = BudgetVec::new(budget);
        slots.try_reserve_exact(tracks.len())?;
        for _ in tracks {
            slots
                .try_push(Track {
                    points: BudgetVec::new(budget),
                    previous: None,
                    previous_sync: None,
                    entries: 0,
                })
                .map_err(|e| e.error)?;
        }
        Ok(Self {
            tracks: slots,
            total: 0,
            stored: 0,
            use_spare_capacity,
            _charge: charge,
        })
    }

    fn record(&mut self, at: usize, slot: &Slot<'a>) -> Option<()> {
        let track = &mut self.tracks.as_mut_slice()[at];
        let row = slot.head.as_ref()?;
        let timestamp = row.demux.dts?;
        let flags = row.demux.flags;
        let key = flags & 1 != 0;
        let admitted = 5 | if slot
            .encoded_edit()
            .is_some_and(EncodedEditPlan::has_dependency_view)
        {
            16
        } else {
            0
        };
        // A verified regular edit can start with a non-sync sample.
        // Fragments also permit non-sync starts at their boundaries.
        if !key && (track.entries == 0 || slot.starts_fragment_run) {
            let regular_prefix =
                track.entries == 0 && row.source.ordinal == 1 && slot.encoded_edit().is_some();
            let fragment_start = row.source.fragment_flags.is_some()
                && row.source.ordinal == track.entries + 1
                && (track.entries == 0 || slot.append_run.is_some_and(|(_, run)| run == 0));
            if !regular_prefix && !fragment_start {
                return None;
            }
        }
        if track.previous.is_some_and(|before| timestamp <= before)
            || flags & !admitted != 0
            || row.source.range.start > i64::MAX as u64
            || row.source.range.end.checked_sub(row.source.range.start)? > MAXIMUM_INDEX_SIZE
        {
            return None;
        }
        if key {
            track.previous_sync = Some(track.entries);
        }
        // Short regular tracks can use their existing checkpoint capacity
        // for earlier restarts without growing the index.
        let short_interval = track.entries.is_multiple_of(SHORT_CHECKPOINT_INTERVAL);
        let spare = self.use_spare_capacity
            && short_interval
            && track.points.len() < track.points.capacity().min(MAX_SHORT_CHECKPOINTS_PER_TRACK);
        // Keep nearby restarts for short fragment sequences and denser tracks
        // such as audio. Limit the extra points so long sources still have room
        // for the regular interval and can drop extra points under pressure.
        let periodic = track.entries.is_multiple_of(CHECKPOINT_INTERVAL);
        let fragment_restart = !periodic
            && slot.saw_fragment
            && (short_interval
                || (slot.starts_fragment_run && slot.append_run.is_some_and(|(_, run)| run == 0)))
            && self.stored < EXTRA_CHECKPOINT_LIMIT
            && track.points.len() < MAX_FRAGMENT_CHECKPOINTS_PER_TRACK
            && track.points.try_reserve(1).is_ok();
        if periodic || spare || fragment_restart {
            if self.stored == MAX_CHECKPOINTS {
                return None;
            }
            if slot.saw_fragment && track.points.is_empty() {
                track.points.try_reserve_exact(1).ok()?;
            }
            track
                .points
                .try_push(Checkpoint {
                    ordinal: track.entries,
                    timestamp,
                    previous_sync: track.previous_sync,
                    slot: slot.try_clone().ok()?,
                })
                .ok()?;
            self.stored += 1;
        }
        track.previous = Some(timestamp);
        track.entries += 1;
        self.total += 1;
        Some(())
    }
}

/// The restart points of a packet cursor.
#[derive(Debug)]
pub(super) enum SeekCheckpoints<'a> {
    /// None are kept.
    None,
    /// The cursor starts recording once its tracks are set up.
    Requested,
    Recording(Arc<Checkpoints<'a>>),
    /// Every packet was recorded.
    Recorded(Arc<Checkpoints<'a>>),
}

impl SeekCheckpoints<'_> {
    pub(super) fn recording(&self) -> bool {
        matches!(self, Self::Recording(_))
    }

    /// The finished restart points, for another cursor over the same tracks.
    pub(super) fn recorded(&self) -> Self {
        match self {
            Self::Recorded(points) => Self::Recorded(Arc::clone(points)),
            _ => Self::None,
        }
    }

    /// Ends the recording of a cursor that has reached its end.
    pub(super) fn finish(&mut self) {
        *self = match std::mem::replace(self, Self::None) {
            Self::Recording(points) | Self::Recorded(points) => Self::Recorded(points),
            Self::None | Self::Requested => Self::None,
        };
    }

    /// Drops the points of an unfinished recording, or the request for one.
    pub(super) fn stop_recording(&mut self) {
        if !matches!(self, Self::Recorded(_)) {
            *self = Self::None;
        }
    }
}

impl<'a> PacketCursor<'a> {
    /// Records restart points for [`prepare_checked_range_seek`](Self::prepare_checked_range_seek)
    /// while the cursor checks its tracks; poll it to its end and rewind it before
    /// using them. Does nothing unless the cursor is a fresh complete-source one.
    /// Recording stops and drops every point at a packet a restart cannot cover,
    /// such as a decode time that does not increase, or when storage runs out.
    pub fn enable_range_seek_checkpoints(&mut self) {
        if matches!(self.phase, Phase::Media) && self.source.is_complete() {
            self.checkpoints = SeekCheckpoints::Requested;
        }
    }

    pub(super) fn initialize_range_seek_checkpoints(&mut self) {
        if !matches!(self.checkpoints, SeekCheckpoints::Requested) {
            return;
        }
        self.checkpoints = SeekCheckpoints::None;
        if i32::try_from(self.limits.max_occurrences).is_ok()
            && self.slots.as_slice().iter().all(|slot| {
                slot.resume_remaining == 0
                    && (slot.track.fragments.is_empty() || slot.track.table.sample_count() == 0)
            })
            && let Ok(points) = Checkpoints::new(self.slots.budget(), self.slots.as_slice())
        {
            self.checkpoints = SeekCheckpoints::Recording(Arc::new(points));
        }
    }

    /// Releases the restart points without moving the cursor; `true` when there
    /// were any.
    pub fn discard_seek_checkpoints(&mut self) -> bool {
        matches!(
            std::mem::replace(&mut self.checkpoints, SeekCheckpoints::None),
            SeekCheckpoints::Recording(_) | SeekCheckpoints::Recorded(_)
        )
    }

    pub(super) fn record_seek_checkpoint(&mut self, at: usize) {
        let recorded = match &mut self.checkpoints {
            SeekCheckpoints::Recording(points) => Arc::get_mut(points)
                .and_then(|points| points.record(at, &self.slots.as_slice()[at])),
            _ => None,
        };
        if recorded.is_none() {
            self.checkpoints = SeekCheckpoints::None;
        }
    }

    /// A seek of track `video` to decode time `timestamp`, in ticks of its demux
    /// time base, from the recorded restart points. The same edit offset and
    /// composition shift apply as in
    /// [`GlobalSeekJob`](crate::compat::mov::seek::GlobalSeekJob).
    /// `None` when there are no points,
    /// recording has not finished, a track has none, or this cursor's limits pass
    /// `limits`. `Error::Unsupported` for `i64::MIN`, the demuxer's null value;
    /// `Error::Invalid` when `video` is not one of the tracks.
    pub fn prepare_checked_range_seek(
        &self,
        video: u32,
        timestamp: i64,
        limits: SeekLimits,
    ) -> Result<Option<RangeSeekJob<'a>>> {
        let SeekCheckpoints::Recorded(index) = &self.checkpoints else {
            return Ok(None);
        };
        let packets = limits.index.packets;
        if self.failed.is_some()
            || index.total > limits.index.max_entries
            || index.total > packets.max_occurrences
            || self.validated > packets.max_source_samples
            || self.source_tracks > packets.max_tracks
            || self.media.len() > packets.max_media_extents
            || self.limits.edit.max_occurrences > packets.edit.max_occurrences
            || self.limits.edit.max_scanned_samples > packets.edit.max_scanned_samples
            || index
                .tracks
                .as_slice()
                .iter()
                .any(|track| track.points.is_empty())
        {
            return Ok(None);
        }
        if timestamp == i64::MIN {
            return Err(Error::Unsupported("seek timestamp is the null value"));
        }
        let reference = self
            .slots
            .as_slice()
            .iter()
            .position(|slot| slot.track.track_id == video)
            .ok_or(Error::Invalid("seek reference track absent"))?;
        let mut slots = BudgetVec::new(self.slots.budget());
        slots.try_reserve_exact(self.slots.len())?;
        Ok(Some(RangeSeekJob {
            index: Arc::clone(index),
            slots,
            media: self.media,
            packet_limits: self.limits,
            source_tracks: self.source_tracks,
            validated: self.validated,
            reference,
            timestamp,
            opus: None,
            skipped: 0,
            maximum_skipped: limits.max_replayed_occurrences,
            stage: RangeStage::Reference(None),
        }))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Search {
    Forward,
    PreviousSync,
    Ready,
}

#[derive(Debug)]
struct TrackSeek<'a> {
    target: i64,
    next: u64,
    best: Option<Checkpoint<'a>>,
    cursor: Slot<'a>,
    previous_sync: Option<u64>,
    fallback: bool,
    search: Search,
}

impl<'a> TrackSeek<'a> {
    fn new(points: &[Checkpoint<'a>], target: i64) -> Result<Self> {
        let at = points.partition_point(|point| point.timestamp <= target);
        let point = points.get(at.saturating_sub(1)).ok_or(NO_POINT)?;
        Ok(Self {
            target,
            next: point.ordinal,
            best: (at == 0).then(|| point.try_clone()).transpose()?,
            cursor: point.slot.try_clone()?,
            previous_sync: point.previous_sync,
            fallback: at == 0,
            search: if at == 0 {
                Search::Ready
            } else {
                Search::Forward
            },
        })
    }

    fn finish_forward(&mut self, points: &[Checkpoint<'a>]) -> Result<()> {
        if self.best.is_some() {
            self.search = Search::Ready;
        } else if let Some(previous_sync) = self.previous_sync {
            // The target falls within a long non-key interval. The recorded
            // preceding sync may be in an earlier interval; restart there.
            self.restart_at(points, previous_sync)?;
        } else {
            self.best = Some(first_point(points)?.try_clone()?);
            self.fallback = true;
            self.search = Search::Ready;
        }
        Ok(())
    }

    fn restart_at(&mut self, points: &[Checkpoint<'a>], ordinal: u64) -> Result<()> {
        let at = points.partition_point(|point| point.ordinal <= ordinal);
        let point = at
            .checked_sub(1)
            .and_then(|at| points.get(at))
            .ok_or(NO_POINT)?;
        point.slot.try_clone_into(&mut self.cursor)?;
        self.next = point.ordinal;
        self.previous_sync = Some(ordinal);
        self.best = None;
        self.search = Search::PreviousSync;
        Ok(())
    }

    fn poll(
        &mut self,
        points: &[Checkpoint<'a>],
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        while self.search != Search::Ready {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if self.cursor.head.is_none() {
                match self.cursor.fill(work, &Source::Complete, false, None)? {
                    CursorStatus::Yield => return Ok(false),
                    CursorStatus::End if self.search == Search::Forward => {
                        self.finish_forward(points)?;
                        continue;
                    }
                    CursorStatus::End => return Err(Error::Invalid("checked seek lost sync")),
                    CursorStatus::Ready => {}
                }
            }
            if !work.try_charge(1) {
                return Ok(false);
            }
            // Returning the head from fill costs 1.72% on a regular seek.
            let head = self
                .cursor
                .head
                .as_ref()
                .ok_or(Error::Invalid("missing seek head"))?;
            let timestamp = head
                .demux
                .dts
                .ok_or(Error::Invalid("checked seek clock missing"))?;
            let key = head.demux.flags & 1 != 0;
            let previous_sync =
                self.search == Search::PreviousSync && self.previous_sync == Some(self.next);
            if self.search == Search::Forward && timestamp > self.target {
                self.finish_forward(points)?;
                continue;
            }
            if previous_sync && !key {
                return Err(Error::Invalid("checked seek lost sync"));
            }
            if previous_sync || (self.search == Search::Forward && key) {
                if let Some(best) = &mut self.best {
                    best.ordinal = self.next;
                    best.timestamp = timestamp;
                    best.previous_sync = Some(self.next);
                    self.cursor.try_clone_into(&mut best.slot)?;
                } else {
                    self.best = Some(Checkpoint {
                        ordinal: self.next,
                        timestamp,
                        previous_sync: Some(self.next),
                        slot: self.cursor.try_clone()?,
                    });
                }
                if previous_sync || timestamp == self.target {
                    self.search = Search::Ready;
                    continue;
                }
            }
            self.next += 1;
            self.cursor.head = None;
        }
        Ok(true)
    }
}

/// The secondary Opus track whose decoder recovery a [`RangeSeekJob`] finds.
#[derive(Clone, Copy, Debug)]
struct OpusTrack<'a> {
    at: usize,
    edit: &'a EncodedEditPlan,
}

/// Where a range seek stands.
// Only `Failed` is small; boxing a search would allocate once more per seek.
#[expect(
    clippy::large_enum_variant,
    reason = "Keep the active track search inline without allocating per track"
)]
#[derive(Debug)]
enum RangeStage<'a> {
    /// Searching the reference track; `None` until the search starts.
    Reference(Option<TrackSeek<'a>>),
    /// The reference track has landed; the other tracks are searched from track `at`
    /// on, and the seek is ready once `at` passes the last one. `scan` is `None` until
    /// the search of track `at` starts.
    Tracks {
        landing: SeekLanding,
        at: usize,
        scan: Option<TrackSearch<'a>>,
    },
    Failed(Error),
}

#[derive(Debug)]
struct TrackSearch<'a> {
    seek: TrackSeek<'a>,
    roll: Roll<'a>,
}

#[derive(Debug)]
enum Roll<'a> {
    /// No recovery is wanted, or it is applied.
    Unneeded,
    /// The search finds the Opus packet from which recovery starts, over the roll
    /// groups of the edit.
    Pending(&'a EncodedEditPlan),
    /// Finding the recovery point; the search restarts there.
    Seeking {
        recovery: Box<OpusRecoverySeek<'a>>,
        edit: &'a EncodedEditPlan,
    },
}

/// A backward seek that reproduces [`super::super::index::GlobalSeekJob`] over the
/// restart points a [`PacketCursor`] recorded. It lands the
/// reference track on its last key packet at or before the target, then each other
/// track on its last key packet at or before the landing's decode time in that
/// track's time base, replaying each from its nearest restart point rather than its
/// first packet. It finishes with a cursor that continues from the landings.
#[derive(Debug)]
pub struct RangeSeekJob<'a> {
    index: Arc<Checkpoints<'a>>,
    slots: BudgetVec<Slot<'a>>,
    media: &'a [Range<u64>],
    packet_limits: super::PacketLimits,
    source_tracks: usize,
    validated: u64,
    reference: usize,
    timestamp: i64,
    opus: Option<OpusTrack<'a>>,
    skipped: u64,
    maximum_skipped: u64,
    stage: RangeStage<'a>,
}

impl<'a> RangeSeekJob<'a> {
    /// Use a secondary regular Opus track's source roll groups for decoder
    /// recovery. Select this before polling the seek. `Error::Invalid` for the
    /// reference track or a missing one; `Error::Unsupported` without an Opus edit.
    pub fn with_opus_recovery(mut self, track_id: u32) -> Result<Self> {
        if !matches!(self.stage, RangeStage::Reference(None)) || self.opus.is_some() {
            return Err(Error::Invalid(
                "Opus recovery must be selected before the seek",
            ));
        }
        let at = self
            .index
            .tracks
            .as_slice()
            .iter()
            .position(|track| {
                track
                    .points
                    .as_slice()
                    .first()
                    .is_some_and(|point| point.slot.track.track_id == track_id)
            })
            .filter(|&at| at != self.reference)
            .ok_or(Error::Invalid("missing secondary Opus track"))?;
        let edit = first_point(self.index.tracks.as_slice()[at].points.as_slice())?
            .slot
            .encoded_edit()
            .ok_or(Error::Unsupported("Opus recovery needs an Opus edit"))?;
        edit.opus_roll_scope()?;
        self.opus = Some(OpusTrack { at, edit });
        Ok(self)
    }

    /// Advances the seek; failures are sticky. `Error::Unsupported` when the
    /// reference track's landing is not a key packet.
    pub fn poll(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<BuildStatus> {
        if let RangeStage::Failed(error) = self.stage {
            return Err(error);
        }
        let result = self.poll_inner(work, cancel);
        if let Err(error) = result {
            self.stage = RangeStage::Failed(error);
        }
        result
    }

    fn poll_inner(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<BuildStatus> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let tracks = self.index.tracks.as_slice();
            match &mut self.stage {
                RangeStage::Failed(error) => return Err(*error),
                RangeStage::Reference(scan) => {
                    let points = tracks[self.reference].points.as_slice();
                    let Some(seek) = scan else {
                        if !work.try_charge(1) {
                            return Ok(BuildStatus::Yield);
                        }
                        *scan = Some(TrackSeek::new(
                            points,
                            search_target(first_point(points)?, self.timestamp),
                        )?);
                        continue;
                    };
                    if !seek.poll(points, work, cancel)? || !work.try_charge(1) {
                        return Ok(BuildStatus::Yield);
                    }
                    let (best, fallback) = (seek.best.take(), seek.fallback);
                    let landing = self.finish_track(best, |job, head, ordinal, timestamp| {
                        if head.demux.flags & 1 == 0 {
                            return Err(Error::Unsupported("seek fallback is not a key packet"));
                        }
                        let mut occurrence = head.clone();
                        occurrence.scheduling_clock = SchedulingClock::SingleTrack;
                        let discarded = occurrence.demux.flags & 4 != 0;
                        let range = &occurrence.source.range;
                        Ok(SeekLanding {
                            requested_timestamp: job.timestamp,
                            selected: IndexEntry {
                                ordinal,
                                track_id: occurrence.track_id,
                                position: range.start as i64,
                                timestamp,
                                flags: if discarded { -1 } else { 1 },
                                raw_flag_bits: if discarded { 3 } else { 1 },
                                size: (range.end - range.start) as u32,
                                min_distance: 0,
                                occurrence,
                            },
                            scanned_entries: job.index.tracks.as_slice()[job.reference].entries,
                            used_first_fallback: fallback,
                            opus_recovery: None,
                        })
                    })?;
                    self.stage = RangeStage::Tracks {
                        landing,
                        at: 0,
                        scan: None,
                    };
                }
                RangeStage::Tracks { at, .. } if *at == tracks.len() => {
                    return Ok(BuildStatus::Ready);
                }
                RangeStage::Tracks { landing, at, scan } => {
                    let points = tracks[*at].points.as_slice();
                    let Some(search) = scan else {
                        if !work.try_charge(1) {
                            return Ok(BuildStatus::Yield);
                        }
                        if *at == self.reference {
                            *at += 1;
                            continue;
                        }
                        let reference_base = self.slots.as_slice()[0].clock()?.demux_base;
                        let first = first_point(points)?;
                        let target_base = first.slot.clock()?.demux_base;
                        let (target, roll) = match self.opus {
                            Some(opus) if opus.at == *at => {
                                let pts = landing
                                    .selected
                                    .occurrence
                                    .demux
                                    .pts
                                    .ok_or(Error::Invalid("missing video landing PTS"))?;
                                let target = opus.edit.opus_seek_timestamp(
                                    pts,
                                    reference_base,
                                    target_base,
                                )?;
                                (target, Roll::Pending(opus.edit))
                            }
                            _ => {
                                let timestamp = reference_base.rescale(
                                    landing.selected.timestamp,
                                    target_base,
                                    Rounding::NearestAway,
                                )?;
                                let target = if let Some(edit) = first.slot.encoded_edit() {
                                    edit.align_seek_timestamp(timestamp, target_base)?
                                } else {
                                    timestamp
                                };
                                (target, Roll::Unneeded)
                            }
                        };
                        if target == i64::MIN {
                            return Err(Error::Unsupported("seek timestamp is the null value"));
                        }
                        *scan = Some(TrackSearch {
                            seek: TrackSeek::new(points, search_target(first, target))?,
                            roll,
                        });
                        continue;
                    };
                    if let Roll::Seeking { recovery, edit } = &mut search.roll {
                        let Some(recovered) = recovery.poll(work, cancel)? else {
                            return Ok(BuildStatus::Yield);
                        };
                        search
                            .seek
                            .restart_at(points, edit.opus_occurrence(recovered.first_sample)?)?;
                        landing.opus_recovery = Some(recovered);
                        search.roll = Roll::Unneeded;
                        continue;
                    }
                    if !search.seek.poll(points, work, cancel)? || !work.try_charge(1) {
                        return Ok(BuildStatus::Yield);
                    }
                    if let Roll::Pending(edit) = search.roll {
                        search.roll = Roll::Seeking {
                            recovery: opus_recovery(self.slots.budget(), &search.seek, edit)?,
                            edit,
                        };
                        continue;
                    }
                    let best = search.seek.best.take();
                    *scan = None;
                    *at += 1;
                    self.finish_track(best, |_, _, _, _| Ok(()))?;
                }
            }
        }
    }

    /// Keeps the slot of the checkpoint a search landed on for the continuing cursor,
    /// after `land` has read its head packet, ordinal and decode time.
    fn finish_track<T>(
        &mut self,
        best: Option<Checkpoint<'a>>,
        land: impl FnOnce(&Self, &PacketOccurrence, u64, i64) -> Result<T>,
    ) -> Result<T> {
        let Checkpoint {
            ordinal,
            timestamp,
            mut slot,
            ..
        } = best.ok_or(Error::Invalid("missing checked seek key"))?;
        let head = slot
            .head
            .as_mut()
            .ok_or(Error::Invalid("missing checked seek head"))?;
        let landed = land(self, head, ordinal, timestamp)?;
        head.scheduling_clock = if self.index.tracks.len() > 1 {
            SchedulingClock::from_demux_clock(head.demux.dts_field, head.media_clock.demux_base)?
        } else {
            SchedulingClock::SingleTrack
        };
        self.slots.try_push(slot).map_err(|failure| failure.error)?;
        self.skipped = self.skipped.checked_add(ordinal).ok_or(Error::Overflow)?;
        Ok(landed)
    }

    /// A packet cursor that continues every track from its landing, and the
    /// reference track's landing. `Error::Invalid` before the seek is ready;
    /// `Error::Policy` when the packets before the landings pass
    /// [`SeekLimits::max_replayed_occurrences`].
    pub fn finish(self) -> Result<(PacketCursor<'a>, SeekLanding)> {
        let landing = match self.stage {
            RangeStage::Tracks { landing, at, .. }
                if at == self.index.tracks.len() && self.slots.len() == at =>
            {
                landing
            }
            RangeStage::Failed(error) => return Err(error),
            _ => return Err(Error::Invalid("checked range seek still pending")),
        };
        crate::require_count(
            self.skipped,
            self.maximum_skipped,
            "range seek replay occurrence count",
        )?;
        // The reference was searched first. Restore catalogue order before merging.
        let mut slots = self.slots;
        slots.as_mut_slice()[..=self.reference].rotate_left(1);
        let mut cursor =
            PacketCursor::from_slots(slots, self.media, self.packet_limits, Source::Complete);
        cursor.source_tracks = self.source_tracks;
        cursor.phase = Phase::Fill;
        cursor.validated = self.validated;
        cursor.generated = self.skipped;
        cursor.checkpoints = SeekCheckpoints::Recorded(self.index);
        Ok((cursor, landing))
    }
}

/// The decoder recovery search, over the roll groups of `edit`, for the Opus track's
/// packet that `seek` found.
fn opus_recovery<'a>(
    pool: &Budget,
    seek: &TrackSeek<'a>,
    edit: &'a EncodedEditPlan,
) -> Result<Box<OpusRecoverySeek<'a>>> {
    let best = seek
        .best
        .as_ref()
        .ok_or(Error::Invalid("missing Opus seek sample"))?;
    let sample = &best
        .slot
        .head
        .as_ref()
        .ok_or(Error::Invalid("missing Opus seek sample"))?
        .source;
    if best.ordinal != edit.opus_occurrence(sample.ordinal)? {
        return Err(Error::Invalid("Opus seek occurrence order"));
    }
    let track = best.slot.track;
    OpusRecoverySeek::new(
        pool,
        track.track_id,
        track.table,
        track.media_base,
        edit.opus_roll_scope()?,
        sample,
    )
}

/// A finished recording holds a point at the first packet of every track.
const NO_POINT: Error = Error::Internal("no restart point before the seek target");

fn first_point<'p, 'a>(points: &'p [Checkpoint<'a>]) -> Result<&'p Checkpoint<'a>> {
    points.first().ok_or(NO_POINT)
}

/// The decode time the search of the track with the restart point `first` looks for after applying the edit offset and
/// composition shift used by the full index search.
/// A query below the signed index range still lands at its first key; every
/// checkpoint has a defined decode time above the null value.
fn search_target(first: &Checkpoint<'_>, target: i64) -> i64 {
    let slot = &first.slot;
    // Binding an edit plan requires a source edit, which excludes the composition shift.
    let offset = if slot.track.edits.is_some() {
        slot.seek_offset()
    } else {
        slot.composition_shift()
    };
    target.saturating_sub(offset)
}
