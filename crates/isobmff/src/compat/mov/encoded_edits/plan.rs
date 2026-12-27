//! The plan of one encoded track's edit and the packet clocks it projects.
#[cfg(doc)]
use super::EncodedEditView;
use crate::{
    Sample,
    boxes::BoxView,
    compat::mov::{
        clocks::ClockField,
        encoded_recovery::{RecoveryFacts, RecoveryObservation, RecoveryResult},
        view::PacketView,
    },
    movie::{EditEntry, EditList},
    sample::DependedOn,
    sample_groups::{RecoveryKind, RecoveryScope},
    table::SampleTable,
};
use std::{alloc::Layout, sync::Arc};
use triergon_core::{Budget, BudgetVec, Error, Reservation, Result, Rounding, Time, TimeBase};
use triergon_framing::opus;

/// The packet clock of a planned track.
#[derive(Clone, Debug)]
pub(super) enum EditTiming {
    Video,
    /// Audio whose packets each hold `frame` media ticks. Trim counts are media ticks
    /// divided by `trim_scale`.
    FixedAudio {
        frame: u32,
        trim_scale: u32,
    },
    Opus(Arc<OpusTiming>),
}

/// A run of equal packet durations, ending at an occurrence count and a media tick.
#[derive(Debug)]
pub(super) struct OpusDurationRun {
    pub(super) end_sample: u64,
    pub(super) end_tick: i128,
    pub(super) ticks: u32,
}

/// The packet durations of an Opus plan and the first sample it retains.
#[derive(Debug)]
pub(super) struct OpusTiming {
    first: u64,
    first_tick: i128,
    durations: BudgetVec<OpusDurationRun>,
    _charge: Reservation,
}

impl OpusTiming {
    /// Shares the timing between the clones of a plan, charged to `pool`.
    pub(super) fn shared(
        pool: &Budget,
        first: u64,
        first_tick: i128,
        durations: BudgetVec<OpusDurationRun>,
    ) -> Result<Arc<Self>> {
        let layout = Layout::new::<[usize; 2]>()
            .extend(Layout::new::<Self>())
            .map_err(|_| Error::Overflow)?
            .0
            .pad_to_align();
        let charge = pool.reserve(layout.size())?;
        Ok(Arc::new(Self {
            first,
            first_tick,
            durations,
            _charge: charge,
        }))
    }

    fn duration(&self, occurrence: u64) -> Result<u32> {
        let runs = self.durations.as_slice();
        runs.get(runs.partition_point(|run| run.end_sample <= occurrence))
            .map(|run| run.ticks)
            .ok_or(Error::Invalid("missing Opus occurrence duration"))
    }

    fn has_decode_tick(&self, tick: i128) -> bool {
        let runs = self.durations.as_slice();
        let row = runs.partition_point(|run| run.end_tick <= tick);
        let start = if row == 0 { 0 } else { runs[row - 1].end_tick };
        runs.get(row)
            .is_some_and(|run| (tick - start) % i128::from(run.ticks) == 0)
    }
}

/// How FFmpeg's MOV demuxer applies an encoded track's edit: the media edit, the source
/// tick at packet time zero, the end of the edit and the samples it keeps. A packet
/// cursor takes it for the table and edit list it was built from
/// ([`PacketSource::edited`](crate::compat::mov::packets::PacketSource::edited)).
#[derive(Clone, Debug)]
pub struct EncodedEditPlan {
    pub(super) source_table: BoxView,
    pub(super) source_edit: BoxView,
    pub(super) entry: EditEntry,
    pub(super) edit_ordinal: u32,
    pub(super) media_base: TimeBase,
    pub(super) movie_base: TimeBase,
    pub(super) anchor: i128,
    pub(super) end: i128,
    pub(super) source_end: i128,
    pub(super) presentation_end: i128,
    pub(super) count: u64,
    pub(super) timing: EditTiming,
    pub(super) video_prefix: u64,
    pub(super) video_last: u64,
    pub(super) video_seek_offset: i64,
    pub(super) dependency_table: bool,
    pub(super) recovery: Option<RecoveryResult>,
}
impl EncodedEditPlan {
    /// The sample groups as [`EncodedEditView::RecoveryContexts`] and
    /// [`EncodedEditView::RangePlayback`] read them; `None` for other views.
    pub fn recovery_observation(&self) -> Option<&RecoveryObservation> {
        match &self.recovery {
            Some(RecoveryResult::Context(observation)) => Some(observation),
            _ => None,
        }
    }
    /// The checked `roll` and `prol` groups of [`EncodedEditView::RecoveryGroups`], and of
    /// [`EncodedEditView::DependencyTable`] for a table with an `sdtp` box; `None`
    /// otherwise.
    pub fn recovery_facts(&self) -> Option<&RecoveryFacts> {
        match &self.recovery {
            Some(RecoveryResult::Facts(facts)) => Some(facts),
            _ => None,
        }
    }
    /// Whether packets take their disposable flag from the table's `sdtp` bytes: for a
    /// table with an `sdtp` box under every view but [`EncodedEditView::Regular`].
    pub(crate) fn has_dependency_view(&self) -> bool {
        self.dependency_table
    }
    /// The `stbl` box of the planned track.
    pub fn source_table(&self) -> &BoxView {
        &self.source_table
    }
    /// The `elst` box.
    pub fn source_edit(&self) -> &BoxView {
        &self.source_edit
    }
    /// The media edit applied, as stored.
    pub fn source_entry(&self) -> EditEntry {
        self.entry
    }
    /// 0-based index of that edit in the `elst` box: 1 after a leading empty edit, else 0.
    pub(crate) fn edit_ordinal(&self) -> u32 {
        self.edit_ordinal
    }
    pub(crate) fn seek_offset(&self) -> i64 {
        self.video_seek_offset
    }
    /// The source tick that becomes packet time zero, in ticks of the media timescale:
    /// packet DTS and PTS are the sample's source DTS and CTS minus it. It is the edit's
    /// media time for audio and, for video, the first presentation time at or after it
    /// (or that of a sync sample that spans the whole edit), lowered by the duration of
    /// a leading empty edit, so it can be negative.
    pub fn anchor_ticks(&self) -> i128 {
        self.anchor
    }
    /// The exclusive end of the edit on the source timeline, in ticks of the media
    /// timescale: where its presentation starts (the media time for audio, the first
    /// presentation time at or after it for video) plus its duration.
    pub fn end_ticks(&self) -> i128 {
        self.end
    }
    /// End of the Opus presentation on the edited timeline: the earlier of the edit's
    /// end and the last sample's end, less the anchor. The last source duration can
    /// shorten the last coded packet. `Error::Unsupported` for another codec's plan.
    fn opus_presentation_end(&self) -> Result<Time> {
        if !matches!(self.timing, EditTiming::Opus(_)) {
            return Err(Error::Unsupported("Opus presentation needs an Opus edit"));
        }
        let end = self.end.min(self.source_end);
        Time::from_ticks(
            end.checked_sub(self.anchor).ok_or(Error::Overflow)?,
            self.media_base,
        )
    }

    pub(crate) fn opus_seek_timestamp(
        &self,
        pts: i64,
        video_base: TimeBase,
        audio_base: TimeBase,
    ) -> Result<i64> {
        let target = Time::from_ticks(i128::from(pts), video_base)?;
        if target >= self.opus_presentation_end()? {
            return Err(Error::Unsupported("Opus seek reaches the presentation end"));
        }
        target.to_i64_ticks(audio_base, Rounding::Floor)
    }

    pub(crate) fn opus_occurrence(&self, sample: u64) -> Result<u64> {
        let EditTiming::Opus(timing) = &self.timing else {
            return Err(Error::Invalid("missing Opus timing"));
        };
        sample.checked_sub(timing.first).ok_or(Error::Unsupported(
            "Opus recovery precedes the retained edit prefix",
        ))
    }

    pub(crate) fn opus_roll_scope(&self) -> Result<RecoveryScope<'_>> {
        if !matches!(self.timing, EditTiming::Opus(_)) {
            return Err(Error::Unsupported("Opus recovery needs an Opus edit"));
        }
        let facts = self
            .recovery_observation()
            .ok_or(Error::Invalid("missing Opus recovery observation"))?
            .source_result()
            .map_err(|fault| fault.error)?;
        let scope = facts.source_scope(RecoveryKind::Roll);
        if scope.mappings.is_none() || scope.track_descriptions.is_none() {
            return Err(Error::Unsupported("missing Opus roll group"));
        }
        Ok(scope)
    }

    pub(crate) fn align_seek_timestamp(&self, timestamp: i64, base: TimeBase) -> Result<i64> {
        let EditTiming::Opus(opus) = &self.timing else {
            return Ok(timestamp);
        };
        // MOV keeps an exact secondary seek hit. Between samples it
        // searches 10 ms earlier. Source roll recovery is a separate policy.
        let source_tick = i128::from(timestamp)
            .checked_add(self.anchor)
            .ok_or(Error::Overflow)?;
        if source_tick >= opus.first_tick
            && source_tick < self.end.min(self.source_end)
            && opus.has_decode_tick(source_tick)
        {
            return Ok(timestamp);
        }
        let lead = Time::new(1, 100)?.to_i64_ticks(base, Rounding::NearestAway)?;
        timestamp.checked_sub(lead).ok_or(Error::Overflow)
    }
    pub(crate) fn matches(
        &self,
        table: &SampleTable,
        edits: &EditList,
        media_base: TimeBase,
        movie_base: TimeBase,
    ) -> bool {
        self.media_base == media_base
            && self.movie_base == movie_base
            && self.count == table.sample_count()
            && self.source_table.same_source(table.raw())
            && self.source_edit.same_source(edits.raw())
    }
    // Return the projected packet and its one-based edit sequence.
    pub(crate) fn project(&self, source: &Sample) -> Result<Option<(PacketView, u64)>> {
        if source.ordinal == 0 || source.ordinal > self.count {
            return Err(Error::Invalid("encoded edit source ordinal"));
        }
        if source.ordinal <= self.video_prefix || source.ordinal > self.video_last {
            return Ok(None);
        }
        let dts = source
            .dts_ticks
            .ok_or(Error::Unsupported("encoded edit source DTS unknown"))?;
        let cts = source
            .cts_ticks
            .ok_or(Error::Unsupported("encoded edit source CTS unknown"))?;
        let audio = !matches!(self.timing, EditTiming::Video);
        if audio && dts >= self.end {
            return Ok(None);
        }
        let (duration, sequence) = match &self.timing {
            EditTiming::Opus(opus) if opus.first > 1 => {
                let Some(occurrence) = source.ordinal.checked_sub(opus.first) else {
                    return Ok(None);
                };
                (opus.duration(occurrence)?, occurrence + 1)
            }
            _ => (source.duration_ticks, source.ordinal - self.video_prefix),
        };
        let dts_field =
            ClockField::from_exact_ticks(dts.checked_sub(self.anchor).ok_or(Error::Overflow)?)?;
        let pts_field =
            ClockField::from_exact_ticks(cts.checked_sub(self.anchor).ok_or(Error::Overflow)?)?;
        let source_end = dts
            .checked_add(i128::from(source.duration_ticks))
            .ok_or(Error::Overflow)?;
        let discard = if audio {
            source_end <= i128::from(self.entry.media_time)
        } else {
            cts < i128::from(self.entry.media_time) || cts >= self.presentation_end
        };
        let packet = PacketView {
            source_ordinal: source.ordinal,
            source_description: source.description_index,
            source_range: source.range.clone(),
            pts: pts_field.api_ticks(),
            dts: dts_field.api_ticks(),
            pts_field,
            dts_field,
            duration: i64::from(duration),
            flags: u32::from(source.is_container_sync())
                | if discard { 4 } else { 0 }
                | if self.dependency_table && source.depended_on() == Some(DependedOn::Unreferenced)
                {
                    16
                } else {
                    0
                },
        };
        Ok(Some((packet, sequence)))
    }
    /// The skip-samples side data FFmpeg's MOV demuxer attaches to the packet of
    /// `source`, a sample of the planned track; `None` for video, past the edit's end and
    /// when nothing is trimmed. The first two little-endian 32-bit words count the
    /// samples to skip at the start and at the end; the last two bytes are zero. DTS
    /// counts use the sample-entry clock; Opus gives the leading count in media ticks and
    /// the trailing count in 48 kHz samples. `Error::Unsupported` for an unknown DTS.
    pub fn skip_samples(&self, source: &Sample) -> Result<Option<[u8; 10]>> {
        let (frame, trim_scale) = match &self.timing {
            EditTiming::Video => return Ok(None),
            EditTiming::FixedAudio { frame, trim_scale } => (*frame, *trim_scale),
            EditTiming::Opus(opus) => return self.opus_skip_samples(opus.first, source),
        };
        let dts = source
            .dts_ticks
            .ok_or(Error::Unsupported("encoded edit source DTS unknown"))?;
        if dts >= self.end {
            return Ok(None);
        }
        let start = if source.ordinal == 1 {
            u32::try_from(self.entry.media_time).map_err(|_| Error::Overflow)?
        } else {
            0
        };
        let next = dts
            .checked_add(i128::from(source.duration_ticks))
            .ok_or(Error::Overflow)?;
        let terminal = source.ordinal == self.count || next >= self.end;
        let end = if terminal {
            let desired = self.end.min(self.source_end);
            // stts can shorten the last DTS packet without changing the
            // number of samples it decodes. Measure trim from the coded size.
            let nominal = dts.checked_add(i128::from(frame)).ok_or(Error::Overflow)?;
            u32::try_from(nominal.checked_sub(desired).ok_or(Error::Overflow)?.max(0))
                .map_err(|_| Error::Overflow)?
        } else {
            0
        };
        Ok(skip_side_data(start.div_ceil(trim_scale), end / trim_scale))
    }

    fn opus_skip_samples(&self, first: u64, source: &Sample) -> Result<Option<[u8; 10]>> {
        let dts = source
            .dts_ticks
            .ok_or(Error::Unsupported("encoded edit source DTS unknown"))?;
        if source.ordinal < first || dts >= self.end {
            return Ok(None);
        }
        let start = if source.ordinal == first {
            u32::try_from(self.anchor.checked_sub(dts).ok_or(Error::Overflow)?)
                .map_err(|_| Error::Overflow)?
        } else {
            0
        };
        let next = dts
            .checked_add(i128::from(source.duration_ticks))
            .ok_or(Error::Overflow)?;
        let end = if next > self.end {
            let padding = next.checked_sub(self.end).ok_or(Error::Overflow)?;
            let pcm_base = TimeBase::new(1, u64::from(opus::SAMPLE_RATE))?;
            let ticks = Time::from_ticks(padding, self.media_base)?
                .to_ticks(pcm_base, Rounding::NearestAway)?;
            u32::try_from(ticks).map_err(|_| Error::Overflow)?
        } else {
            0
        };
        Ok(skip_side_data(start, end))
    }
}

fn skip_side_data(start: u32, end: u32) -> Option<[u8; 10]> {
    if start == 0 && end == 0 {
        return None;
    }
    let mut bytes = [0; 10];
    bytes[..4].copy_from_slice(&start.to_le_bytes());
    bytes[4..8].copy_from_slice(&end.to_le_bytes());
    Some(bytes)
}
