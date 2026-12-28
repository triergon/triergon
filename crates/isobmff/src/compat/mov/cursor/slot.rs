//! One track of a packet cursor: its edit, its clocks and the next packet it offers.
use super::{
    ClockOrigin, DemuxTrack, EditIdentity, PacketOccurrence, PredecessorClock, source::Source,
};
use crate::{
    CursorStatus, Next, Sample,
    compat::mov::{
        clocks::{MediaClock, SchedulingClock},
        edit_list::{DurationBasis, EditCursor},
        encoded_edits::EncodedEditPlan,
        view::{PacketProjector, PacketView},
    },
    interleave::{SourceTrack, TrackSampleCursor},
    movie::EditList,
};
use triergon_core::{Budget, BudgetVec, Error, Result, Rounding, TickScale, TimeBase, WorkBudget};

/// The clock of the sample before the next one, from which a fragment sample without
/// `tfdt` continues.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PreviousClock {
    pub(crate) sample: u64,
    pub(crate) dts: i128,
    pub(crate) signed_dts: i64,
    pub(crate) duration: u32,
    pub(crate) source_known: bool,
}
impl PreviousClock {
    /// The clock of `sample`, decoded at `dts` and reported as `demux`.
    pub(crate) fn of(sample: &Sample, dts: i128, demux: &PacketView) -> Self {
        Self {
            sample: sample.ordinal,
            dts,
            signed_dts: demux.dts_field.signed_ticks(),
            duration: sample.duration_ticks,
            source_known: sample.dts_ticks.is_some(),
        }
    }
    /// The decode time of the next sample where the source states none: the end of this
    /// one. Packets are `offset` media ticks earlier than their samples.
    pub(crate) fn end(&self, offset: i128) -> Result<(i128, ClockOrigin)> {
        let dts = self
            .dts
            .checked_add(i128::from(self.duration))
            .ok_or(Error::Overflow)?;
        // Keep decode accumulation in media ticks. The index checks the
        // witness against the projected DTS of the two adjacent packets.
        let origin = PredecessorClock {
            predecessor_sample: self.sample,
            predecessor_demux_dts_ticks: self.dts.checked_sub(offset).ok_or(Error::Overflow)?,
            predecessor_duration_ticks: self.duration,
            predecessor_source_dts_known: self.source_known,
            derived_dts_ticks: dts.checked_sub(offset).ok_or(Error::Overflow)?,
        };
        Ok((dts, ClockOrigin::PredecessorEnd(origin)))
    }
}
// A layout-matched charged box adds 0.456% to an end-of-file index seek.
#[repr(transparent)]
#[derive(Debug)]
pub(super) struct EditSlot<'a>(BudgetVec<EditCursor<'a>>);

impl<'a> EditSlot<'a> {
    pub(super) fn new(pool: &Budget, cursor: EditCursor<'a>) -> Result<Self> {
        Ok(Self(BudgetVec::try_filled(pool, cursor, 1)?))
    }

    fn try_clone(&self) -> Result<Self> {
        Ok(Self(self.0.try_clone()?))
    }
}

impl<'a> std::ops::Deref for EditSlot<'a> {
    type Target = EditCursor<'a>;

    fn deref(&self) -> &Self::Target {
        &self.0.as_slice()[0]
    }
}

impl std::ops::DerefMut for EditSlot<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0.as_mut_slice()[0]
    }
}

/// How a track's edit list shapes its packets.
#[derive(Debug)]
pub(super) enum SlotEdit<'a> {
    /// The track has no edit list, or its edit is not set up yet.
    None,
    /// The plan of an encoded track, given with the tracks.
    Encoded(&'a EncodedEditPlan),
    /// The walk over the edit list of a regular track.
    List(EditSlot<'a>),
    /// One edit offsets every fragment sample.
    Fragment(FragmentEdit),
}

impl SlotEdit<'_> {
    fn try_clone(&self) -> Result<Self> {
        Ok(match self {
            Self::None => Self::None,
            Self::Encoded(plan) => Self::Encoded(plan),
            Self::List(edited) => Self::List(edited.try_clone()?),
            Self::Fragment(edit) => Self::Fragment(*edit),
        })
    }
}

/// One track of a packet cursor: where it stands and the packet it offers next.
#[derive(Debug)]
#[cfg_attr(target_pointer_width = "64", repr(C))]
pub(super) struct Slot<'a> {
    /// The decode time at or before which the packets of the current fragment run are
    /// discarded.
    pub(super) discard_boundary: Option<i128>,
    pub(super) cursor: TrackSampleCursor<'a>,
    pub(super) head: Option<PacketOccurrence>,
    pub(super) previous_clock: Option<PreviousClock>,
    /// The fragment and run of the latest fragment sample.
    pub(super) append_run: Option<(usize, usize)>,
    pub(super) edit: SlotEdit<'a>,
    /// `None` for a track the cursor does not yield.
    pub(super) clock: Option<MediaClock>,
    pub(super) track: DemuxTrack<'a>,
    /// Packets left to skip before the first one yielded.
    pub(super) resume_remaining: u64,
    /// The least composition offset the demuxer takes into account, at most zero.
    pub(super) shift: i64,
    pub(super) fragment_cto_minimum: i64,
    /// Whether the movie states `trex` defaults for this track of a forward-only input.
    pub(super) front_fragment: bool,
    pub(super) saw_fragment: bool,
    pub(super) starts_fragment_run: bool,
    pub(super) ended: bool,
}
impl<'a> Slot<'a> {
    pub(super) fn new(track: DemuxTrack<'a>, project_clock: bool) -> Result<Self> {
        let source = SourceTrack::new(track.track_id, Some(track.table), track.fragments)?;
        let clock = project_clock
            .then(|| MediaClock::from_source(track.media_base))
            .transpose()?;
        Ok(Self {
            resume_remaining: 0,
            track,
            cursor: TrackSampleCursor::new(source),
            edit: SlotEdit::None,
            head: None,
            clock,
            shift: 0,
            append_run: None,
            discard_boundary: None,
            fragment_cto_minimum: 0,
            front_fragment: false,
            previous_clock: None,
            saw_fragment: false,
            starts_fragment_run: false,
            ended: false,
        })
    }

    pub(super) fn clock(&self) -> Result<MediaClock> {
        self.clock
            .ok_or(Error::Invalid("missing projected media clock"))
    }

    pub(super) fn try_clone(&self) -> Result<Self> {
        Ok(Self {
            resume_remaining: self.resume_remaining,
            track: self.track,
            cursor: self.cursor.clone(),
            edit: self.edit.try_clone()?,
            head: self.head.clone(),
            clock: self.clock,
            shift: self.shift,
            append_run: self.append_run,
            discard_boundary: self.discard_boundary,
            fragment_cto_minimum: self.fragment_cto_minimum,
            front_fragment: self.front_fragment,
            previous_clock: self.previous_clock,
            saw_fragment: self.saw_fragment,
            starts_fragment_run: self.starts_fragment_run,
            ended: self.ended,
        })
    }

    /// Makes `target`, a slot cloned from the same track before, a copy of this
    /// one in place, keeping its edit cursor storage. A slot is several hundred
    /// bytes, so this spares a seek that keeps replacing its best state from
    /// building each one apart and moving it in.
    pub(super) fn try_clone_into(&self, target: &mut Self) -> Result<()> {
        let Self {
            resume_remaining,
            track,
            cursor,
            edit,
            head,
            clock,
            shift,
            append_run,
            discard_boundary,
            fragment_cto_minimum,
            front_fragment,
            previous_clock,
            saw_fragment,
            starts_fragment_run,
            ended,
        } = self;
        match (edit, &mut target.edit) {
            (SlotEdit::List(source), SlotEdit::List(kept)) => (**kept).clone_from(source),
            (source, kept) => *kept = source.try_clone()?,
        }
        target.resume_remaining = *resume_remaining;
        target.track = *track;
        target.cursor.clone_from(cursor);
        target.head.clone_from(head);
        target.clock = *clock;
        target.shift = *shift;
        target.append_run = *append_run;
        target.discard_boundary = *discard_boundary;
        target.fragment_cto_minimum = *fragment_cto_minimum;
        target.front_fragment = *front_fragment;
        target.previous_clock = *previous_clock;
        target.saw_fragment = *saw_fragment;
        target.starts_fragment_run = *starts_fragment_run;
        target.ended = *ended;
        Ok(())
    }

    pub(super) fn encoded_edit(&self) -> Option<&'a EncodedEditPlan> {
        match self.edit {
            SlotEdit::Encoded(plan) => Some(plan),
            _ => None,
        }
    }

    pub(super) fn fragment_edit(&self) -> Option<FragmentEdit> {
        match self.edit {
            SlotEdit::Fragment(edit) => Some(edit),
            _ => None,
        }
    }

    pub(super) fn fragment_edit_offset(&self) -> i64 {
        self.fragment_edit().map_or(0, |edit| edit.packet_offset)
    }

    pub(super) fn seek_offset(&self) -> i64 {
        match self.edit {
            SlotEdit::Encoded(plan) => plan.seek_offset(),
            SlotEdit::Fragment(edit) => edit.media_start,
            SlotEdit::None | SlotEdit::List(_) => 0,
        }
    }

    /// How far the demuxer lowers a seek query of an unedited track before it
    /// searches the index: by the largest amount a composition time it took into
    /// account precedes its decode time, the `ctts` rows that lower a regular track's
    /// decode times and every fragment sample. Zero without such a sample, and for an
    /// edited track, whose query moves by its edit alone.
    pub(super) fn composition_shift(&self) -> i64 {
        if self.track.edits.is_some() {
            return 0;
        }
        -self.shift.min(self.fragment_cto_minimum)
    }

    pub(super) fn source(&self) -> Result<SourceTrack<'a>> {
        SourceTrack::new(
            self.track.track_id,
            Some(self.track.table),
            self.track.fragments,
        )
    }
    fn fragment_origin(&self, sample: &Sample, source: &Source) -> Result<(i128, ClockOrigin)> {
        if sample.dts_ticks.is_some() != sample.cts_ticks.is_some() {
            return Err(Error::Invalid("inconsistent source clock knownness"));
        }
        if let Some(dts) = sample.dts_ticks {
            return Ok((dts, ClockOrigin::SourceClock));
        }
        if let Some(previous) = self.previous_clock {
            if previous.sample.checked_add(1) != Some(sample.ordinal) {
                return Err(Error::Unsupported("predecessor source ordinal gap"));
            }
            return previous.end(i128::from(self.fragment_edit_offset()));
        }
        let start = match source {
            Source::Complete => Some(ClockOrigin::CompleteMediaStart),
            Source::Front(_) => Some(ClockOrigin::FrontSourceMediaStart),
            Source::Partial => None,
        };
        start
            .filter(|_| self.track.table.sample_count() == 0 && sample.ordinal == 1)
            .map(|start| (0, start))
            .ok_or(Error::Unsupported(
                "first origin needs a complete-source context",
            ))
    }
    /// Project the next occurrence into `head`. `micros`, when given, converts
    /// the demux base to the microseconds of a global schedule.
    pub(super) fn fill(
        &mut self,
        work: &mut WorkBudget,
        source: &Source,
        global_schedule: bool,
        micros: Option<&TickScale>,
    ) -> Result<CursorStatus> {
        let clock = self.clock()?;
        let (sample, demux, edit, clock_origin) = if let SlotEdit::Encoded(plan) = self.edit {
            let sample = match self.cursor.poll(work)? {
                Next::Yield => return Ok(CursorStatus::Yield),
                Next::End => return Ok(CursorStatus::End),
                Next::Item(s) => s,
            };
            let Some((demux, sequence)) = plan.project(&sample)? else {
                return Ok(CursorStatus::Yield);
            };
            let edit = EditIdentity {
                sequence,
                edit_ordinal: plan.edit_ordinal(),
                duration_basis: DurationBasis::OriginalDecodeTableOrdinal,
            };
            (sample, demux, Some(edit), ClockOrigin::SourceClock)
        } else if let SlotEdit::List(edited) = &mut self.edit {
            let cursor = &mut **edited;
            match cursor.poll(work)? {
                CursorStatus::Ready => {
                    let occurrence = cursor.take_occurrence()?;
                    (
                        occurrence.source,
                        occurrence.demux,
                        Some(EditIdentity {
                            sequence: occurrence.sequence,
                            edit_ordinal: occurrence.edit_ordinal,
                            duration_basis: occurrence.duration_basis,
                        }),
                        ClockOrigin::SourceClock,
                    )
                }
                other => return Ok(other),
            }
        } else {
            let sample = match self.cursor.poll(work)? {
                Next::Item(sample) => sample,
                Next::Yield => return Ok(CursorStatus::Yield),
                Next::End => return Ok(CursorStatus::End),
            };
            let view = PacketProjector::new(
                self.track.media_base,
                if self.saw_fragment {
                    None
                } else {
                    self.track.table.sync_entry_count()
                },
            );
            let (dts, clock_origin) = if sample.fragment_flags.is_some() {
                self.fragment_origin(&sample, source)?
            } else {
                (
                    sample
                        .dts_ticks
                        .ok_or(Error::Unsupported("source DTS unknown"))?,
                    ClockOrigin::SourceClock,
                )
            };
            let mut demux = if sample.fragment_flags.is_some() {
                let offset = i128::from(self.fragment_edit_offset());
                let presentation_dts = dts.checked_sub(offset).ok_or(Error::Overflow)?;
                view.project_fragment(&sample, presentation_dts, self.fragment_cto_minimum)?
            } else {
                view.project_regular(&sample, self.shift)?
            };
            if sample.fragment_flags.is_some() {
                let run = self
                    .cursor
                    .active_fragment_run()
                    .ok_or(Error::Invalid("fragment sample has no source run"))?;
                self.starts_fragment_run = self.append_run != Some(run);
                if self.starts_fragment_run {
                    // Fix the discard threshold at the preceding index tail for this run,
                    // including after a rollback.
                    self.discard_boundary = Some(
                        self.previous_clock
                            .map_or(i128::from(i64::MIN), |previous| {
                                i128::from(previous.signed_dts)
                            }),
                    );
                    self.append_run = Some(run);
                }
                if self
                    .discard_boundary
                    .is_some_and(|previous| i128::from(demux.dts_field.signed_ticks()) <= previous)
                {
                    demux.flags |= 4;
                }
            }
            if sample.fragment_flags.is_some() || source.is_front() {
                self.previous_clock = Some(PreviousClock::of(&sample, dts, &demux));
            }
            let edit = self
                .fragment_edit()
                .map(|edit| edit.identity(sample.ordinal));
            (sample, demux, edit, clock_origin)
        };
        let scheduling_clock = if source.is_front() {
            SchedulingClock::NonseekableSourcePosition(demux.source_range.start)
        } else if global_schedule {
            match micros {
                Some(micros) => SchedulingClock::from_scaled_clock(demux.dts_field, micros)?,
                None => SchedulingClock::from_demux_clock(demux.dts_field, clock.demux_base)?,
            }
        } else {
            SchedulingClock::SingleTrack
        };
        self.head = Some(PacketOccurrence {
            track_id: self.track.track_id,
            source: sample,
            demux,
            edit,
            clock_origin,
            media_clock: clock,
            scheduling_clock,
        });
        Ok(CursorStatus::Ready)
    }
}

pub(crate) fn fragment_media_start(edits: &EditList) -> Result<i64> {
    if edits.len() != 1 {
        return Err(UNSUPPORTED_FRAGMENT_EDIT);
    }
    fragment_media_start_at(edits, 0)
}

const UNSUPPORTED_FRAGMENT_EDIT: Error =
    Error::Unsupported("fragment edit needs open-ended rate-one media");

fn fragment_media_start_at(edits: &EditList, at: u32) -> Result<i64> {
    let edit = edits.entry(at)?;
    // An initialization edit with zero duration spans every later fragment.
    if edit.segment_duration != 0
        || edit.media_time < 0
        || edit.rate_integer != 1
        || edit.rate_fraction != 0
    {
        return Err(UNSUPPORTED_FRAGMENT_EDIT);
    }
    Ok(edit.media_time)
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct FragmentEdit {
    pub(crate) packet_offset: i64,
    media_start: i64,
    leading_empty: bool,
}

impl FragmentEdit {
    pub(super) fn new(
        edits: &EditList,
        movie_base: TimeBase,
        media_base: TimeBase,
    ) -> Result<Self> {
        let (at, delay) = match edits.len() {
            1 => (0, 0),
            2 => {
                let empty = edits.entry(0)?;
                if !empty.is_empty() || empty.rate_integer != 1 || empty.rate_fraction != 0 {
                    return Err(UNSUPPORTED_FRAGMENT_EDIT);
                }
                // The empty interval is in movie ticks. Project its duration
                // once onto the track clock before applying the media start.
                let delay = empty
                    .duration(movie_base)?
                    .to_i64_ticks(media_base, Rounding::NearestAway)?;
                (1, delay)
            }
            _ => return Err(UNSUPPORTED_FRAGMENT_EDIT),
        };
        let media_start = fragment_media_start_at(edits, at)?;
        Ok(Self {
            packet_offset: media_start.checked_sub(delay).ok_or(Error::Overflow)?,
            media_start,
            leading_empty: at != 0,
        })
    }

    pub(crate) fn identity(self, sequence: u64) -> EditIdentity {
        EditIdentity {
            sequence,
            edit_ordinal: 1 + u32::from(self.leading_empty),
            duration_basis: DurationBasis::FragmentDecodeDelta,
        }
    }
}
