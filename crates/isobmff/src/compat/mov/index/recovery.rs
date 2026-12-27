//! Recovery for an unedited regular track after complete-source range validation fails.

use super::{Context, IndexEntry, MAXIMUM_INDEX_SIZE, SeekLanding, SeekLimits, SeekPlan};
use crate::{
    BuildStatus, CursorStatus, Next, Sample,
    compat::mov::{
        clocks::{MediaClock, SchedulingClock, composition_shift_rows},
        cursor::{ClockOrigin, DemuxTrack, PacketOccurrence},
        view::PacketProjector,
    },
    table::SampleCursor,
};
use std::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};
use triergon_core::{Budget, Error, Result, WorkBudget};

/// A backward seek on one track as FFmpeg's MOV demuxer does it: reads the track's
/// index and selects the last key entry whose timestamp is at or before the target,
/// or the first key entry when there is none. The target is in ticks of the track's
/// demux time base, as the demuxer's seek takes it, and is not rounded.
///
/// The demuxer first lowers the target by the track's composition shift: the largest
/// amount by which a composition time it took into account precedes its decode time
/// (ISO/IEC 14496-12 section 8.6.1.3), from every `ctts` row but the last two and from
/// every fragment sample. A regular track's index times lie that far below its decode
/// times, so the seek lands on the last key whose decode time is at or before the
/// target; a fragmented track's index keeps the decode times, so there the key's decode
/// time lies at least the shift before the target. The standard's presentation mapping
/// (sections 8.6.6 and 8.6.1.3) would compare composition times instead.
///
/// The index times are the demuxer's signed 64-bit field. A decode time from 2^63 on,
/// which a version 1 `tfdt` may state (section 8.8.12), reads there as a negative time
/// and is compared as one, as the demuxer compares it; the source samples keep such
/// times exact.
#[derive(Debug)]
pub struct SeekJob<'a> {
    validated: super::SeekJob<'a>,
    recovery: Option<Box<RecoverySeek<'a>>>,
}

impl<'a> SeekJob<'a> {
    /// A seek of `track`, whose samples lie in `media`, to `timestamp`, reading
    /// the track as [`IndexCursor::new_complete_source`](super::IndexCursor::new_complete_source)
    /// does. `Error::Unsupported`
    /// for `i64::MIN`, the demuxer's null value.
    pub fn new_complete_source(
        pool: &Budget,
        track: DemuxTrack<'a>,
        media: &'a [Range<u64>],
        timestamp: i64,
        limits: SeekLimits,
    ) -> Result<Self> {
        let validated = super::SeekJob::build(
            Context {
                pool: pool.clone(),
                track,
                media,
                limits,
                encoded_edits: None,
            },
            timestamp,
        )?;
        Ok(Self {
            validated,
            recovery: None,
        })
    }

    /// Seeks after draining a complete source. Reuses the media-range and clock
    /// checks of the drained cursor for its track. Fails when the cursor has
    /// not ended cleanly or `timestamp` is the null value.
    #[cfg(feature = "reference-trace")]
    pub fn after_drain(
        checked: &super::PacketCursor<'a>,
        track_id: u32,
        timestamp: i64,
        max_entries: u64,
    ) -> Result<Self> {
        if timestamp == i64::MIN {
            return Err(Error::Unsupported("seek timestamp is the null value"));
        }
        let (cursor, track) = checked.fork_index_track(track_id)?;
        let (pool, media, packets) = checked.checked_index_inputs();
        let limits = SeekLimits {
            index: super::IndexLimits {
                packets,
                max_entries,
            },
            ..SeekLimits::default()
        };
        let mut seek = Self::new_complete_source(pool, track, media, timestamp, limits)?;
        seek.validated.index = super::IndexCursor::from_cursor(
            cursor,
            max_entries,
            super::IndexCursor::starts_before_sync(track),
            false,
        );
        Ok(seek)
    }

    /// Advances the seek. When a regular unedited track fails range validation,
    /// the selected key's range is checked independently. Failures are sticky.
    pub fn poll(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<BuildStatus> {
        match self.validated.poll(work, cancel) {
            Err(error) => self.recover(error, work, cancel),
            status => status,
        }
    }

    #[cold]
    #[inline(never)]
    fn recover(
        &mut self,
        error: Error,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStatus> {
        if let Some(recovery) = &mut self.recovery {
            return recovery.poll(work, cancel);
        }
        let context = &self.validated.context;
        if !self.validated.index.cursor.failed_range_validation()
            || !context.track.fragments.is_empty()
            || context.track.edits.is_some()
            || context.track.table.has_partial_sync_samples()
            || context.track.table.has_dependency_table()
        {
            return Err(error);
        }
        self.recovery
            .insert(Box::new(RecoverySeek::new(
                context,
                self.validated.timestamp,
                error,
            )?))
            .poll(work, cancel)
    }

    /// The plan of a ready seek; `Error::Invalid` before it is ready.
    pub fn finish(mut self) -> Result<SeekPlan<'a>> {
        let (landing, recovery) = match self.recovery {
            Some(recovery) => {
                let (landing, replay) = recovery.finish()?;
                (landing, Some(replay))
            }
            None => (self.validated.take_landing()?.0, None),
        };
        Ok(SeekPlan {
            context: self.validated.context,
            landing,
            recovery,
        })
    }
}

#[derive(Debug)]
pub(super) struct RecoverySeek<'a> {
    replay: RecoveryReplay<'a>,
    scan: SampleCursor<'a>,
    target: i64,
    damage: Error,
    shift_row: u32,
    maximum: u64,
    selected: Option<SampleCursor<'a>>,
    landing: Option<SeekLanding>,
    failure: Option<Error>,
}

impl<'a> RecoverySeek<'a> {
    pub(super) fn new(context: &Context<'a>, target: i64, damage: Error) -> Result<Self> {
        let track = context.track;
        let scan = track.table.cursor();
        Ok(Self {
            replay: RecoveryReplay {
                cursor: scan,
                track_id: track.track_id,
                media: context.media,
                clock: MediaClock::from_source(track.media_base)?,
                shift: 0,
            },
            scan,
            target,
            damage,
            shift_row: 0,
            maximum: context
                .limits
                .index
                .max_entries
                .min(context.limits.index.packets.max_occurrences)
                .min(context.limits.index.packets.max_source_samples),
            selected: None,
            landing: None,
            failure: None,
        })
    }

    pub(super) fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStatus> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        let result = self.poll_inner(work, cancel);
        if let Err(error) = result {
            self.failure = Some(error);
        }
        result
    }

    fn poll_inner(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<BuildStatus> {
        let table = self.scan.table();
        let composition = table.composition_runs();
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if self.landing.is_some() {
                return Ok(BuildStatus::Ready);
            }
            if let Some(runs) = composition
                && self.shift_row < composition_shift_rows(runs.count)
            {
                if !work.try_charge(1) {
                    return Ok(BuildStatus::Yield);
                }
                let offset = runs.word(self.shift_row, 4)?.cast_signed();
                self.replay.shift = self.replay.shift.min(i64::from(offset));
                self.shift_row += 1;
                continue;
            }
            if self.scan.ordinal() == table.sample_count() {
                let selected = self.selected.ok_or(self.damage)?;
                let mut validate = selected;
                let sample = match validate.poll(work).map_err(|_| self.damage)? {
                    Next::Item(sample) => sample,
                    Next::Yield => return Ok(BuildStatus::Yield),
                    Next::End => return Err(self.damage),
                };
                let source_time = sample.dts_ticks.ok_or(self.damage)?;
                let ordinal = selected.ordinal();
                let occurrence = self
                    .replay
                    .checked_occurrence(sample)
                    .map_err(|_| self.damage)?;
                let position =
                    i64::try_from(occurrence.source.range.start).map_err(|_| self.damage)?;
                let size =
                    u32::try_from(occurrence.source.range.end - occurrence.source.range.start)
                        .ok()
                        .filter(|size| u64::from(*size) <= MAXIMUM_INDEX_SIZE)
                        .ok_or(self.damage)?;
                let timestamp = occurrence.demux.dts.ok_or(self.damage)?;
                self.replay.cursor = selected;
                self.landing = Some(SeekLanding {
                    requested_timestamp: self.target,
                    selected: IndexEntry {
                        ordinal,
                        track_id: self.replay.track_id,
                        position,
                        timestamp,
                        flags: 1,
                        raw_flag_bits: 1,
                        size,
                        min_distance: 0,
                        occurrence,
                    },
                    scanned_entries: self.scan.ordinal(),
                    used_first_fallback: source_time > i128::from(self.target),
                    opus_recovery: None,
                });
                return Ok(BuildStatus::Ready);
            }
            if !work.try_charge(1) {
                return Ok(BuildStatus::Yield);
            }
            let before = self.scan;
            // Locate the index key by its clock and sync table. An address that
            // overflows in one chunk cannot carry into the next chunk's base.
            let (ordinal, dts, sync) = self.scan.skip_seek_fields()?;
            crate::require_count(ordinal, self.maximum, "MOV seek replay occurrence count")?;
            if i64::try_from(dts).is_err() {
                return Err(self.damage);
            }
            let key = sync || (ordinal == 1 && table.sync_entry_count() == Some(0));
            if key && (self.selected.is_none() || dts <= i128::from(self.target)) {
                self.selected = Some(before);
            }
        }
    }

    pub(super) fn finish(self) -> Result<(SeekLanding, RecoveryReplay<'a>)> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        let landing = self.landing.ok_or(Error::Invalid("seek plan not ready"))?;
        Ok((landing, self.replay))
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct RecoveryReplay<'a> {
    cursor: SampleCursor<'a>,
    track_id: u32,
    media: &'a [Range<u64>],
    clock: MediaClock,
    shift: i64,
}

impl RecoveryReplay<'_> {
    fn checked_occurrence(&self, source: Sample) -> Result<PacketOccurrence> {
        // The ordinary validation pass already checked the ordering of these extents.
        let at = self
            .media
            .partition_point(|extent| extent.start <= source.range.start);
        let extent = at
            .checked_sub(1)
            .and_then(|at| self.media.get(at))
            .ok_or(Error::Invalid("sample outside mdat"))?;
        source.require_within(extent.clone())?;
        let projector = PacketProjector::new(
            self.clock.source_base.require()?,
            self.cursor.table().sync_entry_count(),
        );
        let demux = projector.project_regular(&source, self.shift)?;
        Ok(PacketOccurrence {
            track_id: self.track_id,
            source,
            demux,
            edit: None,
            clock_origin: ClockOrigin::SourceClock,
            media_clock: self.clock,
            scheduling_clock: SchedulingClock::SingleTrack,
        })
    }

    pub(super) fn poll(
        &mut self,
        work: &mut WorkBudget,
        next: u64,
        maximum: u64,
        ready: &mut Option<PacketOccurrence>,
    ) -> Result<CursorStatus> {
        match self.cursor.poll(work)? {
            Next::Yield => Ok(CursorStatus::Yield),
            Next::End => Ok(CursorStatus::End),
            Next::Item(sample) => {
                crate::require_count(
                    next.checked_add(1).ok_or(Error::Overflow)?,
                    maximum,
                    "MOV seek replay occurrence count",
                )?;
                *ready = Some(self.checked_occurrence(sample)?);
                Ok(CursorStatus::Ready)
            }
        }
    }
}
