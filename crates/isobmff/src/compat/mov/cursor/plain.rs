//! Tracks whose packets are their samples in order, which an index reads from the
//! tables, and the packet state a seek keeps for the cursor that continues from it.
use super::{
    Check, PacketCursor, PacketLimits, Phase,
    slot::{PreviousClock, Slot, SlotEdit},
    source::Source,
};
use crate::{
    CursorStatus,
    compat::mov::{
        clocks::SchedulingClock,
        edit_list::{EmitPrepare, EmitStart},
    },
    fragment::{FragmentCursor, FragmentIndex},
    interleave::TrackSampleCursor,
    table::{SampleCursor, SampleTable},
};
use std::{ops::Range, sync::atomic::AtomicBool};
use triergon_core::{Budget, BudgetVec, Error, Result, WorkBudget};

/// A track whose occurrences are its samples in order, each once; see
/// [`PacketCursor::prepare_plain`].
#[derive(Clone, Copy, Debug)]
pub(crate) enum PlainSource<'a> {
    /// A regular table, projected with its composition shift.
    Regular { table: &'a SampleTable, shift: i64 },
    /// Fragments alone, whose decode times the fragment edit offsets.
    Fragments {
        track_id: u32,
        fragments: &'a [FragmentIndex],
        edit_offset: i64,
    },
    /// A regular table under one media edit, after at most an empty one.
    Edited(EmitStart<'a>),
}

/// One step of [`PacketCursor::prepare_plain`].
#[derive(Debug)]
pub(crate) enum PlainPrepare<'a> {
    Ready(Option<PlainSource<'a>>),
    Yield,
}

/// Where a [`PlainSource`] track continues from.
#[derive(Clone, Copy, Debug)]
pub(crate) enum PlainStart<'a> {
    Regular(SampleCursor<'a>),
    /// The sample with this ordinal, under the track's edit.
    Edited(u64),
    /// The cursor over fragment `next_fragment - 1` that produces the sample,
    /// the sample before it, if any, and the discard boundary of its run.
    Fragment {
        next_fragment: usize,
        cursor: FragmentCursor<'a>,
        previous: Option<PreviousSample>,
        discard_boundary: Option<i128>,
    },
}

/// A fragment sample's clock and the run that holds it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PreviousSample {
    pub(crate) clock: PreviousClock,
    pub(crate) run: (usize, usize),
}

/// One track's packet state at an occurrence its index produced: what a
/// complete-source cursor over the same tracks holds for this track once a
/// resume point has replayed it to that occurrence.
#[derive(Debug)]
pub(crate) struct TrackResume<'a> {
    /// The occurrence's position in the track, from zero.
    occurrence: u64,
    /// The samples whose extents the index checked.
    validated: u64,
    /// The track's slot, with the occurrence as its head.
    slot: Slot<'a>,
}

impl<'a> PacketCursor<'a> {
    /// Stores this one-track complete-source cursor's state at its ready
    /// occurrence, the `occurrence`-th from zero, in `resume`, in place of and
    /// in the storage of a state this method stored there before.
    pub(crate) fn store_track_resume(
        &self,
        occurrence: u64,
        resume: &mut Option<TrackResume<'a>>,
    ) -> Result<()> {
        let ([slot], Some(0), true) =
            (self.slots.as_slice(), self.ready, self.source.is_complete())
        else {
            return Err(Error::Invalid(
                "track resume needs a ready one-track complete cursor",
            ));
        };
        if let Some(kept) = resume {
            kept.occurrence = occurrence;
            kept.validated = self.validated;
            return slot.try_clone_into(&mut kept.slot);
        }
        *resume = Some(TrackResume {
            occurrence,
            validated: self.validated,
            slot: slot.try_clone()?,
        });
        Ok(())
    }

    /// The slot of a prepared one-track complete-source cursor that has produced
    /// nothing yet and yields packets from its first one.
    fn prepared_slot(&self) -> Option<&Slot<'a>> {
        let [slot] = self.slots.as_slice() else {
            return None;
        };
        let prepared = matches!(self.phase, Phase::Fill)
            && self.at == 0
            && self.generated == 0
            && self.source.is_complete()
            && matches!(self.check, Check::None)
            && slot.head.is_none()
            && slot.resume_remaining == 0
            && slot.previous_clock.is_none()
            && !matches!(slot.edit, SlotEdit::Encoded(_))
            && self.validated != 0
            && self.validated <= self.limits.max_occurrences;
        prepared.then_some(slot)
    }

    /// A prepared one-track cursor's track when its occurrences are its samples
    /// in order with unedited clocks: a regular table with no edit list, partial
    /// sync or dependency samples, or fragments alone.
    fn plain_track(&self) -> Option<PlainSource<'a>> {
        let slot = self
            .prepared_slot()
            .filter(|slot| !matches!(slot.edit, SlotEdit::List(_)))?;
        let table = slot.track.table;
        if !slot.saw_fragment
            && slot.track.edits.is_none()
            && !table.has_partial_sync_samples()
            && !table.has_dependency_table()
        {
            return Some(PlainSource::Regular {
                table,
                shift: slot.shift,
            });
        }
        (slot.saw_fragment && table.sample_count() == 0).then_some(PlainSource::Fragments {
            track_id: slot.track.track_id,
            fragments: slot.track.fragments,
            edit_offset: slot.fragment_edit_offset(),
        })
    }

    /// Prepares a one-track complete-source cursor and finds whether its
    /// occurrences can be read from its tables: those of a [`PlainSource`].
    pub(crate) fn prepare_plain(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<PlainPrepare<'a>> {
        match self.prepare(work, cancel)? {
            CursorStatus::Yield => return Ok(PlainPrepare::Yield),
            CursorStatus::End => return Ok(PlainPrepare::Ready(None)),
            CursorStatus::Ready => {}
        }
        if let Some(source) = self.plain_track() {
            return Ok(PlainPrepare::Ready(Some(source)));
        }
        // A regular track under a media edit emits each sample once.
        if self.prepared_slot().is_none_or(|slot| slot.saw_fragment) {
            return Ok(PlainPrepare::Ready(None));
        }
        let SlotEdit::List(edited) = &mut self.slots.as_mut_slice()[0].edit else {
            return Ok(PlainPrepare::Ready(None));
        };
        Ok(match edited.prepare_emit(work)? {
            EmitPrepare::Ready(start) => PlainPrepare::Ready(Some(PlainSource::Edited(start))),
            EmitPrepare::Yield => PlainPrepare::Yield,
            EmitPrepare::Unsuited => PlainPrepare::Ready(None),
        })
    }

    /// Continue a cursor that [`prepare_plain`](Self::prepare_plain) found plain
    /// from `start`, as though the occurrences before it had been produced.
    /// `false` when the work is spent.
    pub(crate) fn start_plain_at(
        &mut self,
        start: PlainStart<'a>,
        work: &mut WorkBudget,
    ) -> Result<bool> {
        if let PlainStart::Edited(ordinal) = start {
            if self.prepared_slot().is_some()
                && let SlotEdit::List(edited) = &mut self.slots.as_mut_slice()[0].edit
            {
                return edited.skip_to(ordinal, work);
            }
            return Err(Error::Invalid("plain start needs a prepared edited track"));
        }
        let source = self
            .plain_track()
            .ok_or(Error::Invalid("plain start needs a prepared plain track"))?;
        let slot = &mut self.slots.as_mut_slice()[0];
        match (source, start) {
            (PlainSource::Regular { table, .. }, PlainStart::Regular(cursor))
                if std::ptr::eq(cursor.table(), table) =>
            {
                slot.cursor = TrackSampleCursor::from_regular(slot.source()?, cursor);
            }
            (
                PlainSource::Fragments { fragments, .. },
                PlainStart::Fragment {
                    next_fragment,
                    cursor,
                    previous,
                    discard_boundary,
                },
            ) if next_fragment > 0 && next_fragment <= fragments.len() => {
                slot.cursor =
                    TrackSampleCursor::from_fragment(slot.source()?, next_fragment, cursor);
                slot.previous_clock = previous.map(|previous| previous.clock);
                slot.append_run = previous.map(|previous| previous.run);
                slot.discard_boundary = discard_boundary;
            }
            _ => return Err(Error::Invalid("plain start from another track")),
        }
        Ok(true)
    }

    /// The complete-source cursor over these tracks, in catalogue order, that
    /// [`resume_at`](Self::resume_at) reaches by replaying each
    /// track to its resumed occurrence. Every track's extents were checked when
    /// its state was kept.
    pub(crate) fn from_track_resumes(
        budget: &Budget,
        resumes: &[TrackResume<'a>],
        media: &'a [Range<u64>],
        limits: PacketLimits,
    ) -> Result<Self> {
        limits.require_tracks(resumes.len(), media.len())?;
        let total = |value: fn(&TrackResume<'_>) -> u64| {
            resumes.iter().try_fold(0u64, |sum, resume| {
                sum.checked_add(value(resume)).ok_or(Error::Overflow)
            })
        };
        crate::require_count(
            total(|resume| resume.slot.track.table.sample_count())?,
            limits.max_source_samples,
            "packet source sample count",
        )?;
        let skipped = total(|resume| resume.occurrence)?;
        crate::require_count(skipped, limits.max_occurrences, "packet occurrence count")?;
        // A replay checks the extents again, failing at the first sample past the limit.
        let validated = total(|resume| resume.validated)?;
        crate::require_count(
            validated.min(limits.max_source_samples.saturating_add(1)),
            limits.max_source_samples,
            "packet source sample count",
        )?;
        let mut slots = BudgetVec::new(budget);
        slots.try_reserve_exact(resumes.len())?;
        for resume in resumes {
            let mut slot = resume.slot.try_clone()?;
            // The index scheduled its one track alone.
            if resumes.len() > 1 {
                let base = slot.clock()?.demux_base;
                if let Some(head) = &mut slot.head {
                    head.scheduling_clock =
                        SchedulingClock::from_demux_clock(head.demux.dts_field, base)?;
                }
            }
            slots.try_push(slot).map_err(|error| error.error)?;
        }
        let mut cursor = Self::from_slots(slots, media, limits, Source::Complete);
        cursor.validated = validated;
        cursor.generated = skipped;
        cursor.phase = Phase::Fill;
        Ok(cursor)
    }
}
