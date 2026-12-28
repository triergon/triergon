//! The scan of an encoded track's samples that settles what its edit keeps.
use super::{AAC_SAMPLE_TICKS, DOLBY_SAMPLE_TICKS, EncodedEditView};
use crate::{Access, Sample, movie::EditEntry, sample::DependedOn, table::SampleTable};
use std::num::NonZeroU32;
use triergon_core::{Error, Result};

/// The packet clock a codec's samples must follow, with what the scan learns of it.
#[derive(Clone, Copy, Debug)]
#[repr(u8)]
pub(super) enum FrameClock {
    Video,
    Opus {
        /// The last tick at which the first retained sample can start.
        preroll_boundary: i128,
        first: u64,
        first_tick: i128,
    },
    Aac,
    Dolby,
    Dts {
        /// Media ticks per sample of the sample-entry clock.
        scale: u32,
        /// The coded frame duration; the first sample's when the entry has none.
        duration: Option<NonZeroU32>,
    },
}

/// What the samples read so far say about one media edit.
#[derive(Debug)]
pub(super) struct EditScan {
    pub(super) view: EncodedEditView,
    pub(super) entry: EditEntry,
    pub(super) descriptions: u32,
    /// Whether the view reads the table's `sdtp` box and the table has one.
    pub(super) dependency_table: bool,
    pub(super) max_samples: u64,
    pub(super) clock: FrameClock,
    /// Exclusive end of the edit on the source timeline.
    pub(super) end: i128,
    pub(super) anchor: Option<i128>,
    /// The latest composition time at or after `end`.
    pub(super) maximum_cts: Option<i128>,
    pub(super) leading_video: Option<LeadingVideoEdit>,
    pub(super) source_end: i128,
    pub(super) count: u64,
    /// The track starts with a non-sync sample.
    pub(super) non_sync_prefix: bool,
    /// A sync sample is presented at or after `end`.
    pub(super) sync_after_edit: bool,
}

impl EditScan {
    fn range_playback(&self) -> bool {
        self.view == EncodedEditView::RangePlayback
    }

    /// Checks the next sample of `table` in decode order against the view and the
    /// codec's clock and adds it to the scan.
    pub(super) fn admit(&mut self, table: &SampleTable, sample: &Sample) -> Result<()> {
        if sample.duration_ticks == 0
            || sample.partial_sync
            || (sample.dependency.is_some() && !self.dependency_table)
            || sample.access == Access::Unknown
            || (sample.description_index == 0 || sample.description_index > self.descriptions)
            || sample.fragment_flags.is_some()
            || sample
                .composition_offset
                .is_some_and(|x| x.version() != 0 || x.raw_bits() > i32::MAX as u32)
        {
            return Err(Error::Unsupported(
                "encoded edit recovery/clock/config profile",
            ));
        }
        if self.view == EncodedEditView::DependencyTable
            && sample.depended_on() == Some(DependedOn::Reserved)
        {
            return Err(Error::Unsupported(
                "encoded dependency view reserved depended-on value",
            ));
        }
        let dts = sample
            .dts_ticks
            .ok_or(Error::Unsupported("encoded edit source DTS unknown"))?;
        let cts = sample
            .cts_ticks
            .ok_or(Error::Unsupported("encoded edit source CTS unknown"))?;
        let duration = i128::from(sample.duration_ticks);
        if self.count == 0 {
            let allows_non_sync = self.range_playback()
                && matches!(self.clock, FrameClock::Video)
                && cts == i128::from(self.entry.media_time);
            self.non_sync_prefix = !sample.is_container_sync();
            if dts != 0 || (!allows_non_sync && self.non_sync_prefix) {
                return Err(Error::Unsupported("encoded edit initial source/key origin"));
            }
        }
        if dts != self.source_end {
            return Err(Error::Invalid("encoded edit source decode continuity"));
        }
        self.count = self.count.checked_add(1).ok_or(Error::Overflow)?;
        crate::require_count(self.count, self.max_samples, "encoded edit sample count")?;
        match &mut self.clock {
            FrameClock::Dts { duration, .. } => {
                // A DTS entry without a coded frame clock uses its first sample.
                let frame = if let Some(frame) = duration {
                    frame.get()
                } else {
                    *duration = NonZeroU32::new(sample.duration_ticks);
                    sample.duration_ticks
                };
                if cts != dts
                    || !sample.is_container_sync()
                    || sample.duration_ticks > frame
                    || (self.count < table.sample_count() && sample.duration_ticks != frame)
                    || (self.count == 1
                        && i64::from(sample.duration_ticks) <= self.entry.media_time)
                {
                    return Err(Error::Unsupported(
                        "encoded DTS source packet clock profile",
                    ));
                }
            }
            FrameClock::Dolby => {
                if cts != dts || sample.duration_ticks != DOLBY_SAMPLE_TICKS {
                    return Err(Error::Unsupported(
                        "encoded Dolby source packet clock profile",
                    ));
                }
            }
            FrameClock::Aac => {
                if cts != dts
                    || (sample.duration_ticks > AAC_SAMPLE_TICKS && !self.range_playback())
                {
                    return Err(Error::Unsupported(
                        "encoded AAC source packet clock profile",
                    ));
                }
            }
            FrameClock::Opus {
                preroll_boundary,
                first,
                first_tick,
            } => {
                if cts != dts || !sample.is_container_sync() {
                    return Err(Error::Invalid("Opus sample timing or sync flag"));
                }
                if dts <= *preroll_boundary {
                    *first = sample.ordinal;
                    *first_tick = dts;
                }
            }
            FrameClock::Video => self.admit_video(table, sample, dts, cts)?,
        }
        self.source_end = dts.checked_add(duration).ok_or(Error::Overflow)?;
        Ok(())
    }

    fn admit_video(
        &mut self,
        table: &SampleTable,
        sample: &Sample,
        dts: i128,
        cts: i128,
    ) -> Result<()> {
        let media_start = i128::from(self.entry.media_time);
        // A reordered sync sample at the edit start can replace the prefix even when
        // decoded after its first sample.
        if self.non_sync_prefix && cts <= media_start && sample.is_container_sync() {
            return Err(Error::Unsupported("encoded edit initial source/key origin"));
        }
        if let Some(video) = &mut self.leading_video {
            // Keep the decode dependencies from the last sync sample at or before the
            // media edit's start.
            if cts <= media_start && sample.is_container_sync() {
                video.restart(sample, dts, cts, media_start, self.end)?;
                self.anchor = None;
            }
            let visible = (media_start..self.end).contains(&cts);
            video.extend(sample, dts, cts, visible, self.end, table)?;
        }
        if cts >= media_start && self.anchor.is_none_or(|prior| cts < prior) {
            self.anchor = Some(cts);
        }
        // The presentation anchor can only extend the scan's end.
        if cts >= self.end {
            self.maximum_cts = Some(self.maximum_cts.map_or(cts, |prior| prior.max(cts)));
            self.sync_after_edit |= sample.is_container_sync();
        }
        Ok(())
    }
}

/// The decode span of a video edit that follows a leading empty edit.
#[derive(Clone, Copy, Debug)]
pub(super) struct LeadingVideoEdit {
    /// Ticks of the leading empty edit.
    gap: i64,
    /// Samples before the sync sample that decoding starts from.
    prefix: u64,
    first_decode: i128,
    /// The start of that sync sample when it is presented across the whole edit.
    overlapping_sync: Option<i128>,
    first_visible_decode: Option<i128>,
    last_sample: Option<u64>,
    waiting_for_sync: bool,
    last_cts: i128,
    last_decode_end: i128,
}

/// The samples a plan keeps and the clocks it gives them.
#[derive(Clone, Copy, Debug)]
pub(super) struct DecodeSpan {
    pub(super) anchor: i128,
    /// Samples dropped before the first kept one.
    pub(super) prefix: u64,
    /// Ordinal of the last kept sample.
    pub(super) last: u64,
    pub(super) seek_offset: i64,
}

impl LeadingVideoEdit {
    pub(super) fn new(gap: i64) -> Self {
        Self {
            gap,
            prefix: 0,
            first_decode: 0,
            overlapping_sync: None,
            first_visible_decode: None,
            last_sample: None,
            waiting_for_sync: false,
            last_cts: 0,
            last_decode_end: 0,
        }
    }

    /// Starts the decode span at a sync sample presented no later than the edit.
    fn restart(
        &mut self,
        sample: &Sample,
        dts: i128,
        cts: i128,
        media_start: i128,
        end: i128,
    ) -> Result<()> {
        let presented_until = cts
            .checked_add(i128::from(sample.duration_ticks))
            .ok_or(Error::Overflow)?;
        *self = Self {
            prefix: sample.ordinal - 1,
            first_decode: dts,
            overlapping_sync: (cts < media_start && presented_until >= end).then_some(cts),
            last_cts: cts,
            ..Self::new(self.gap)
        };
        Ok(())
    }

    /// Adds a sample to the decode span, or checks that one after its end is not
    /// `visible`.
    fn extend(
        &mut self,
        sample: &Sample,
        dts: i128,
        cts: i128,
        visible: bool,
        end: i128,
        table: &SampleTable,
    ) -> Result<()> {
        if self.last_sample.is_some() {
            return if visible {
                Err(Error::Unsupported("displayed sample after AVC decode tail"))
            } else {
                Ok(())
            };
        }
        if visible && self.first_visible_decode.is_none() {
            self.first_visible_decode = Some(dts);
        }
        let duration = i128::from(sample.duration_ticks);
        self.last_cts = self.last_cts.max(cts);
        self.last_decode_end = dts.checked_add(duration).ok_or(Error::Overflow)?;
        // Continue through a sync boundary so the decoder can finish the displayed
        // pictures. An explicit composition table can require one further GOP.
        if sample.is_container_sync()
            && (self.waiting_for_sync || cts.checked_add(duration).ok_or(Error::Overflow)? >= end)
        {
            if self.waiting_for_sync || !table.has_composition_offsets() {
                self.last_sample = Some(sample.ordinal);
            } else {
                self.waiting_for_sync = true;
            }
        }
        Ok(())
    }

    /// The start of the only kept sample when the edit lies within its presentation.
    /// MOV retains that packet as discard and places it at the end of the leading empty
    /// edit.
    pub(super) fn overlapping_sync(&self) -> Option<i128> {
        self.overlapping_sync
            .filter(|_| self.last_sample == Some(self.prefix + 1))
    }

    /// The kept samples of an edit of `edit_ticks` whose presentation starts at source
    /// tick `anchor`, in a track of `count` samples.
    pub(super) fn span(&self, anchor: i128, edit_ticks: i128, count: u64) -> Result<DecodeSpan> {
        let gap = i128::from(self.gap);
        let origin = anchor.checked_sub(gap).ok_or(Error::Overflow)?;
        let first = self
            .first_decode
            .checked_sub(origin)
            .ok_or(Error::Overflow)?;
        let last = self
            .last_decode_end
            .max(self.last_cts)
            .checked_sub(origin)
            .ok_or(Error::Overflow)?;
        let end = edit_ticks.checked_add(gap).ok_or(Error::Overflow)?;
        if first <= i128::from(i64::MIN)
            || last > i128::from(i64::MAX)
            || end >= i128::from(i64::MAX)
        {
            // An unrepresentable edited track has no usable packets. Other tracks keep
            // their own edits.
            return Ok(DecodeSpan {
                anchor: origin,
                prefix: 0,
                last: 0,
                seek_offset: 0,
            });
        }
        // MOV seeks from the decode time of the first displayed sample, while packet DTS
        // retains the composition lead.
        let first_visible = self
            .first_visible_decode
            .or(self.overlapping_sync().map(|_| self.first_decode))
            .ok_or(Error::Invalid("missing video presentation start"))?;
        let seek_offset = anchor.checked_sub(first_visible).ok_or(Error::Overflow)?;
        Ok(DecodeSpan {
            anchor: origin,
            prefix: self.prefix,
            last: self.last_sample.unwrap_or(count),
            seek_offset: i64::try_from(seek_offset).map_err(|_| Error::Overflow)?,
        })
    }
}
