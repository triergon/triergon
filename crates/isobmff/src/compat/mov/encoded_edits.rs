//! Edit-list plans for encoded tracks, as FFmpeg's MOV demuxer applies one rate-one
//! media edit, optionally after a leading empty edit. [`EncodedEditJob`] scans the
//! track's metadata and samples once and returns an [`EncodedEditPlan`], with which the
//! packet cursor shifts packet clocks, marks discarded packets and reports skip-samples
//! side data. Source samples, edits, configuration and clocks are not changed.
use crate::{
    CursorStatus, Next, Sample,
    compat::mov::{
        encoded_configs::{validate_configs, validate_range_configs},
        encoded_recovery::{RecoveryResult, RecoveryWalk},
        encoded_stream::{EncodedEntryKind, EncodedStream},
    },
    movie::{EditEntry, EditList},
    table::{SampleCursor, SampleTable},
};
use std::sync::atomic::AtomicBool;
use triergon_core::{
    Budget, BudgetVec, Charged, Error, InputCursor, InputToken, Result, Rounding, SourceId, Time,
    TimeBase, WorkBudget,
};
use triergon_framing::{
    BuildStep,
    aac::{self, AacAscParser, AacConfigLimits, AacSource},
    ac3::{Ac3ConfigKind, Ac3ConfigLimits, Ac3ConfigParser, Ac3Configuration},
};

pub(crate) mod fragment_aac;
mod plan;
mod scan;
pub use plan::EncodedEditPlan;
use plan::{EditTiming, OpusDurationRun, OpusTiming};
use scan::{DecodeSpan, EditScan, FrameClock, LeadingVideoEdit};

const AAC_SAMPLE_TICKS: u32 = 1024;
// ETSI TS 102 366 Annex F.2: an AC-3 or E-AC-3 ISO media sample covers six blocks.
const DOLBY_SAMPLE_TICKS: u32 = 1536;

/// Bounds of an encoded edit scan; exceeding one is `Error::Policy`.
#[derive(Clone, Copy, Debug)]
pub struct EncodedEditLimits {
    /// Samples in the track, and `sbgp` runs in each of its recovery groups.
    pub max_samples: u64,
}
impl Default for EncodedEditLimits {
    fn default() -> Self {
        Self {
            max_samples: 1_000_000,
        }
    }
}
/// The track an [`EncodedEditPlan`] is built for.
#[derive(Debug)]
pub struct EncodedEditContext<'a> {
    /// The track's sample table.
    pub table: &'a SampleTable,
    /// The track's `elst` edit list.
    pub edits: &'a EditList,
    /// The admitted stream of the table's first description.
    pub stream: &'a EncodedStream,
    /// The `mdhd` timescale as a time base; it must equal the stream's time base.
    pub media_base: TimeBase,
    /// The `mvhd` timescale as a time base, in which the edit durations are stored.
    pub movie_base: TimeBase,
}

/// Which tracks an [`EncodedEditJob`] plans and which of their side tables it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodedEditView {
    /// AVC, HEVC and AAC LC tracks without an `sdtp` box.
    Regular,
    /// Those of [`Regular`](Self::Regular), and tracks with an `sdtp` box: a packet is
    /// disposable when no other sample depends on it, as in FFmpeg's MOV demuxer. The
    /// `roll` and `prol` groups of such a track are checked as
    /// [`RecoveryGroups`](Self::RecoveryGroups) checks them. The reserved `sdtp` value is
    /// `Error::Unsupported`.
    DependencyTable,
    /// Those of [`DependencyTable`](Self::DependencyTable) and the reserved `sdtp` value.
    /// The `roll` and `prol` groups of every track are checked and kept in
    /// [`EncodedEditPlan::recovery_facts`] but not applied, as FFmpeg's MOV demuxer does
    /// not apply them. A fault in either group fails the job. Other grouping types are
    /// skipped unless they can change the demuxer's key-frame flags.
    RecoveryGroups,
    /// Those of [`RecoveryGroups`](Self::RecoveryGroups), but a fault in the groups is
    /// kept in [`EncodedEditPlan::recovery_observation`] instead of failing the job.
    /// `sync` groups and `rap ` mappings are `Error::Unsupported`.
    RecoveryContexts,
    /// The streams of [`EncodedEntryView::RangePlayback`], with sample groups read as
    /// [`RecoveryContexts`](Self::RecoveryContexts) does. Leading encoder-delay edits are
    /// admitted for AC-3, E-AC-3 and DTS. AVC and DTS also support a leading empty edit
    /// before the media edit. AAC uses the sample durations in `stts` and the coded frame
    /// length for trim. Opus uses the edit list for priming and keeps each source
    /// duration. A video edit can begin on the presentation tick of a non-sync sample at
    /// decode origin.
    ///
    /// [`EncodedEntryView::RangePlayback`]: crate::compat::mov::encoded::EncodedEntryView::RangePlayback
    RangePlayback,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum EditStage {
    Initialize,
    Scan,
    Finalize,
    Taken,
}

/// Plans an encoded track's edit as FFmpeg's MOV demuxer applies it: scans the track's
/// sample groups, configuration and samples once and returns an [`EncodedEditPlan`].
/// Poll the job with the input cursor the sample table was read from.
#[derive(Debug)]
pub struct EncodedEditJob<'a> {
    context: EncodedEditContext<'a>,
    cursor: SampleCursor<'a>,
    pending: Option<Sample>,
    pool: Budget,
    source: SourceId,
    token: InputToken,
    stage: EditStage,
    failed: Option<Error>,
    // Keeping the plan in a phase enum adds up to 0.166% open instructions.
    result: Option<EncodedEditPlan>,
    edit_ordinal: u32,
    scan: EditScan,
    opus_durations: BudgetVec<OpusDurationRun>,
    aac_program: Option<Box<Charged<AacAscParser>>>,
    dolby_config: Option<Ac3ConfigParser>,
    recovery_walk: Option<RecoveryWalk>,
    recovery: Option<RecoveryResult>,
}

/// The one media edit of a track and the empty edit before it.
struct MediaEdit {
    /// 0-based position of the media edit in the edit list.
    ordinal: u32,
    /// Length of the empty edit before it in media ticks; 0 without one.
    leading_ticks: i64,
    entry: EditEntry,
}
impl MediaEdit {
    /// Finds the media edit. `delayed_video` admits a leading empty edit, as a DTS core
    /// track does; `Error::Unsupported` for any other edit list.
    fn find(context: &EncodedEditContext<'_>, delayed_video: bool) -> Result<Self> {
        let (ordinal, leading_ticks) = match context.edits.len() {
            1 => (0, 0),
            2 if context.stream.dts.is_some() || delayed_video => {
                let leading = context.edits.entry(0)?;
                if !leading.is_empty()
                    || leading.segment_duration == 0
                    || leading.rate_integer != 1
                    || leading.rate_fraction != 0
                {
                    let reason = if delayed_video {
                        "AVC leading empty rate-one edit required"
                    } else {
                        "DTS leading empty rate-one edit required"
                    };
                    return Err(Error::Unsupported(reason));
                }
                (
                    1,
                    leading
                        .duration(context.movie_base)?
                        .to_i64_ticks(context.media_base, Rounding::NearestAway)?,
                )
            }
            _ => {
                return Err(Error::Unsupported(
                    "encoded single nonempty rate-one edit required",
                ));
            }
        };
        let entry = context.edits.entry(ordinal)?;
        if entry.media_time < 0
            || entry.segment_duration == 0
            || entry.rate_integer != 1
            || entry.rate_fraction != 0
        {
            return Err(Error::Unsupported(
                "encoded single nonempty rate-one edit required",
            ));
        }
        Ok(Self {
            ordinal,
            leading_ticks,
            entry,
        })
    }
}
/// The frame clock an edit is trimmed by, and for DTS the media tick where the
/// presentation starts.
fn frame_clock(
    context: &EncodedEditContext<'_>,
    media_time: i64,
    leading_ticks: i64,
) -> Result<(FrameClock, Option<i128>)> {
    if let Some(dts) = context.stream.dts {
        let (scale, frame) = dts.media_clock(context.media_base)?;
        if frame.is_none() && context.table.sample_count() < 2 {
            return Err(Error::Unsupported("DTS edit needs a coded frame clock"));
        }
        let anchor = i128::from(media_time)
            .checked_sub(i128::from(leading_ticks))
            .ok_or(Error::Overflow)?;
        let clock = FrameClock::Dts {
            scale,
            duration: frame.and_then(std::num::NonZeroU32::new),
        };
        return Ok((clock, Some(anchor)));
    }
    let clock = match context.stream.kind() {
        EncodedEntryKind::Aac => FrameClock::Aac,
        EncodedEntryKind::Ac3 | EncodedEntryKind::Eac3 => FrameClock::Dolby,
        EncodedEntryKind::Opus => FrameClock::Opus {
            preroll_boundary: 0,
            first: 1,
            first_tick: 0,
        },
        _ => FrameClock::Video,
    };
    Ok((clock, None))
}

impl<'a> EncodedEditJob<'a> {
    /// Plans one rate-one media edit with a nonnegative media time for a track with one
    /// description, under [`EncodedEditView::Regular`]. `Error::Unsupported` for another
    /// edit list, codec, clock or sample layout; `Error::ForeignPool` when the context is
    /// not in `input`'s pool.
    pub fn new(
        context: EncodedEditContext<'a>,
        input: &InputCursor,
        limits: EncodedEditLimits,
    ) -> Result<Self> {
        context.stream.kind().require_regular_codec()?;
        Self::for_descriptions(context, 1, input, limits, EncodedEditView::Regular)
    }
    /// Like [`new`](Self::new), under `view` and for a track with one or more
    /// descriptions. `configs` holds one admitted stream per `stsd` entry, in order, and
    /// is checked as
    /// [`EncodedInitial::new`](crate::compat::mov::encoded::EncodedInitial::new) checks
    /// it, except that range playback admits every codec. An audio track must have one
    /// description.
    pub fn with_view(
        context: EncodedEditContext<'a>,
        configs: &[EncodedStream],
        input: &InputCursor,
        limits: EncodedEditLimits,
        view: EncodedEditView,
    ) -> Result<Self> {
        if view == EncodedEditView::RangePlayback {
            validate_range_configs(context.table, configs, input.budget())?;
        } else {
            validate_configs(context.table, configs, input.budget())?;
        }
        let descriptions = u32::try_from(configs.len()).map_err(|_| Error::Overflow)?;
        let mut job = Self::for_descriptions(context, descriptions, input, limits, view)?;
        let table = job.context.table;
        job.recovery_walk = match view {
            EncodedEditView::Regular => None,
            EncodedEditView::DependencyTable if !job.scan.dependency_table => None,
            EncodedEditView::DependencyTable | EncodedEditView::RecoveryGroups => {
                Some(RecoveryWalk::new(table, limits.max_samples)?)
            }
            EncodedEditView::RecoveryContexts | EncodedEditView::RangePlayback => {
                Some(RecoveryWalk::for_context(table, limits.max_samples)?)
            }
        };
        if view == EncodedEditView::RangePlayback {
            job.open_configuration(input)?;
        }
        Ok(job)
    }
    /// Opens the configuration record that gives an audio track its frame clock: an AAC
    /// program configuration, `dac3` or `dec3`.
    fn open_configuration(&mut self, input: &InputCursor) -> Result<()> {
        let stream = self.context.stream;
        let kind = match stream.kind() {
            EncodedEntryKind::Aac => {
                let config = &stream.demux().extradata;
                if config.as_ref().get(1).is_some_and(|byte| byte & 0x78 == 0) {
                    let parser = AacAscParser::new(
                        input.budget(),
                        AacSource {
                            source: input.source(),
                            generation: input.token().generation(),
                            offset: 0,
                        },
                        config.clone(),
                        AacConfigLimits {
                            maximum_record_bytes: 4096,
                            maximum_pce_elements: 64,
                            maximum_comment_bytes: 255,
                        },
                    )?;
                    let parser = Charged::try_new(
                        input.budget(),
                        size_of::<Charged<AacAscParser>>(),
                        || parser,
                    )?;
                    self.aac_program = Some(Box::new(parser));
                }
                return Ok(());
            }
            EncodedEntryKind::Ac3 => Ac3ConfigKind::Dac3,
            EncodedEntryKind::Eac3 => Ac3ConfigKind::Dec3,
            _ => return Ok(()),
        };
        let raw = stream.configuration_box();
        let payload = raw
            .bytes()
            .slice(usize::from(raw.header().header_size)..raw.bytes().len())?;
        self.dolby_config = Some(Ac3ConfigParser::new(
            input.budget(),
            input.source(),
            payload,
            kind,
            Ac3ConfigLimits {
                // Stream admission already bounded this owned box.
                maximum_record_bytes: raw.bytes().len(),
                maximum_independent_substreams: 8,
                maximum_input_window: 4,
            },
        )?);
        Ok(())
    }
    fn for_descriptions(
        context: EncodedEditContext<'a>,
        descriptions: u32,
        input: &InputCursor,
        limits: EncodedEditLimits,
        view: EncodedEditView,
    ) -> Result<Self> {
        let kind = context.stream.kind();
        let range_playback = view == EncodedEditView::RangePlayback;
        // Only range playback reads the `dac3`/`dec3` record that gives a Dolby edit its
        // frame clock.
        if !range_playback && matches!(kind, EncodedEntryKind::Ac3 | EncodedEntryKind::Eac3) {
            return Err(Error::Unsupported("encoded codec requires range playback"));
        }
        if !context.table.raw().bytes().belongs_to(input.budget())
            || !context.edits.raw().bytes().belongs_to(input.budget())
            || !context
                .stream
                .configuration_box()
                .bytes()
                .belongs_to(input.budget())
        {
            return Err(Error::ForeignPool);
        }
        let delayed_video = range_playback && kind == EncodedEntryKind::Avc;
        let MediaEdit {
            ordinal: edit_ordinal,
            leading_ticks,
            entry,
        } = MediaEdit::find(&context, delayed_video)?;
        if context.table.descriptions().len() != descriptions as usize
            || context.table.sample_count() == 0
            || context.media_base != context.stream.demux().time_base
        {
            return Err(Error::Unsupported(
                "encoded edit description count, empty table or time base",
            ));
        }
        let declared = &context.table.descriptions()[0];
        if !declared
            .raw()
            .same_source(context.stream.source_description().raw())
        {
            return Err(Error::Invalid("encoded edit configuration association"));
        }
        let (clock, anchor) = frame_clock(&context, entry.media_time, leading_ticks)?;
        let table = context.table;
        Ok(Self {
            context,
            cursor: table.cursor(),
            pending: None,
            pool: input.budget().clone(),
            source: input.source(),
            token: input.token(),
            stage: EditStage::Initialize,
            failed: None,
            result: None,
            edit_ordinal,
            scan: EditScan {
                view,
                entry,
                descriptions,
                dependency_table: view != EncodedEditView::Regular && table.has_dependency_table(),
                max_samples: limits.max_samples,
                clock,
                end: 0,
                anchor,
                maximum_cts: None,
                leading_video: (delayed_video && edit_ordinal != 0)
                    .then(|| LeadingVideoEdit::new(leading_ticks)),
                source_end: 0,
                count: 0,
                non_sync_prefix: false,
                sync_after_edit: false,
            },
            opus_durations: BudgetVec::new(input.budget()),
            aac_program: None,
            dolby_config: None,
            recovery_walk: None,
            recovery: None,
        })
    }
    fn validate_dolby_clock(&self, config: Ac3Configuration) -> Result<()> {
        let sample_rate =
            crate::fields::u32_at(self.context.stream.source_description().raw().payload(), 24)?;
        let rate = sample_rate >> 16;
        let config_matches_rate = match config {
            Ac3Configuration::Dac3(config) => {
                let fields = config.fields();
                fields.syntax_issues().is_empty() && fields.sample_rate_hz() == Some(rate)
            }
            Ac3Configuration::Dec3(config) => config.substreams().iter().all(|fields| {
                fields.syntax_issues().is_empty() && fields.sample_rate_hz() == Some(rate)
            }),
        };
        if self.scan.descriptions != 1
            || self.context.media_base.numerator() != 1
            || self.context.media_base.denominator() != u64::from(rate)
            || sample_rate & 0xffff != 0
            || !config_matches_rate
            || self.scan.entry.media_time >= i64::from(DOLBY_SAMPLE_TICKS)
        {
            return Err(Error::Unsupported(
                "encoded Dolby audio clock other than the sample rate",
            ));
        }
        Ok(())
    }
    fn check(
        &self,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<()> {
        crate::require_input_generation(input, &self.pool, self.source, self.token.generation())?;
        input.read_into(&mut [], work, cancel)?;
        Ok(())
    }
    /// Scans the track within `work`; `Ready` when the plan can be taken.
    /// `Error::Unsupported` for a track outside the view's profile. Every later call
    /// returns the same error.
    pub fn poll(
        &mut self,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<CursorStatus> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        let value = self.inner(input, work, cancel);
        if let Err(error) = value {
            self.failed = Some(error);
            self.result = None;
        }
        value
    }
    fn inner(
        &mut self,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<CursorStatus> {
        self.check(input, work, cancel)?;
        if self.result.is_some() {
            return Ok(CursorStatus::Ready);
        }
        if self.stage == EditStage::Taken {
            return Ok(CursorStatus::End);
        }
        if !self.poll_setup(work, cancel)? {
            return Ok(CursorStatus::Yield);
        }
        loop {
            if self.stage == EditStage::Finalize {
                if !self.collect_opus_durations(work)? || !work.try_charge(1) {
                    return Ok(CursorStatus::Yield);
                }
                self.result = Some(self.build_plan()?);
                return Ok(CursorStatus::Ready);
            }
            if let Some(sample) = &self.pending {
                if !work.try_charge(1) {
                    return Ok(CursorStatus::Yield);
                }
                self.scan.admit(self.context.table, sample)?;
                self.pending = None;
                continue;
            }
            match self.cursor.poll(work)? {
                Next::Yield => return Ok(CursorStatus::Yield),
                Next::Item(sample) => self.pending = Some(sample),
                Next::End => self.stage = EditStage::Finalize,
            }
        }
    }
    /// Polls the jobs that precede the scan: recovery groups, the AAC program and
    /// Dolby configurations, and the edit's clock. `false` when the budget ran out.
    fn poll_setup(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<bool> {
        if let Some(walk) = &mut self.recovery_walk {
            self.recovery = walk.poll(work, cancel)?;
            if self.recovery.is_none() {
                return Ok(false);
            }
            self.recovery_walk = None;
        }
        if let Some(parser) = &mut self.aac_program {
            let config = match parser.step(work, cancel)? {
                BuildStep::Ready(config) => config,
                BuildStep::Yield => return Ok(false),
                BuildStep::Complete => return Err(Error::Invalid("missing AAC program")),
            };
            let facts = config.facts();
            if config.syntax_issues() != 0
                || config.program_config().is_none()
                || !(1..=8).contains(&facts.core_channels)
                || facts.sbr.is_present()
                || facts.ps.is_present()
            {
                return Err(Error::Unsupported("encoded AAC program clock"));
            }
            self.aac_program = None;
        }
        if self.stage == EditStage::Initialize {
            if !work.try_charge(1) {
                return Ok(false);
            }
            self.start_scan()?;
            self.stage = EditStage::Scan;
        }
        if let Some(parser) = &mut self.dolby_config {
            let config = match parser.step(work, cancel)? {
                BuildStep::Yield => return Ok(false),
                BuildStep::Ready(config) => config,
                BuildStep::Complete => return Err(Error::Invalid("Dolby configuration invariant")),
            };
            self.validate_dolby_clock(config)?;
            self.dolby_config = None;
            self.scan.anchor = Some(i128::from(self.scan.entry.media_time));
        }
        Ok(true)
    }
    /// Places the edit on the source timeline and checks the codec's frame clock.
    fn start_scan(&mut self) -> Result<()> {
        let media_base = self.context.media_base;
        let scan = &mut self.scan;
        let media_start = i128::from(scan.entry.media_time);
        let duration = scan.entry.duration(self.context.movie_base)?;
        let rounding = if scan.leading_video.is_some()
            || matches!(scan.clock, FrameClock::Dts { .. } | FrameClock::Aac)
        {
            // The MOV view rounds these edit durations to the nearest media tick before
            // choosing the end of the edit.
            Rounding::NearestAway
        } else {
            Rounding::Floor
        };
        let ticks = duration.to_ticks(media_base, rounding)?;
        scan.end = media_start.checked_add(ticks).ok_or(Error::Overflow)?;
        if scan.end <= media_start {
            return Err(Error::Unsupported("encoded edit sub-tick duration"));
        }
        match &mut scan.clock {
            FrameClock::Video | FrameClock::Dts { .. } => {}
            FrameClock::Opus {
                preroll_boundary, ..
            } => {
                // Opus in ISO BMFF, section 4.4. dOps PreSkip does not determine the
                // presentation window.
                scan.anchor = Some(media_start);
                // The MOV view retains the sample at or before one second of history when
                // an edit crops the front of the track.
                *preroll_boundary =
                    media_start - Time::new(1, 1)?.to_ticks(media_base, Rounding::Floor)?;
            }
            FrameClock::Aac => {
                let range_playback = scan.view == EncodedEditView::RangePlayback;
                // Indexed AAC-LC with 1024 core samples. Range playback also accepts the
                // out-of-band program validated above.
                let [a, c, ..] = *self.context.stream.demux().extradata.as_ref() else {
                    return Err(Error::Invalid("encoded AAC configuration size"));
                };
                let index = ((a & 7) << 1) | (c >> 7);
                let channel_configuration = (c >> 3) & 15;
                let program = range_playback && channel_configuration == 0;
                if a >> 3 != 2
                    || c & 7 != 0
                    || (!program && aac::fixed_channel_count(channel_configuration).is_none())
                    || (!range_playback && channel_configuration > 7)
                    || aac::indexed_frequency(index).map(u64::from)
                        != Some(media_base.denominator())
                    || media_base.numerator() != 1
                {
                    return Err(Error::Unsupported(
                        "encoded AAC LC frame clock not established",
                    ));
                }
                scan.anchor = Some(media_start);
                if media_start > i128::from(AAC_SAMPLE_TICKS) * 3 {
                    return Err(Error::Unsupported(
                        "encoded AAC long preroll not established",
                    ));
                }
            }
            FrameClock::Dolby => {
                if Time::from_ticks(ticks, media_base)? != duration {
                    return Err(Error::Unsupported("encoded Dolby edit fractional duration"));
                }
            }
        }
        Ok(())
    }
    /// Collects the decode runs an Opus plan projects durations from. `false` when the
    /// budget ran out.
    fn collect_opus_durations(&mut self, work: &mut WorkBudget) -> Result<bool> {
        if !matches!(self.scan.clock, FrameClock::Opus { .. }) {
            return Ok(true);
        }
        // The MOV duration run starts at the first retained occurrence. Keep the source
        // sample clock intact alongside that projection.
        let runs = self.context.table.decode_runs();
        loop {
            let previous = self.opus_durations.as_slice().last();
            let samples = previous.map_or(0, |run| run.end_sample);
            let end_tick = previous.map_or(0, |run| run.end_tick);
            if samples >= self.scan.count {
                return Ok(true);
            }
            if !work.try_charge(1) {
                return Ok(false);
            }
            let row = self.opus_durations.len() as u32;
            let count = u64::from(runs.word(row, 0)?);
            let ticks = runs.word(row, 4)?;
            let end_sample = samples.checked_add(count).ok_or(Error::Overflow)?;
            let end_tick = end_tick
                .checked_add(i128::from(count) * i128::from(ticks))
                .ok_or(Error::Overflow)?;
            self.opus_durations
                .try_push(OpusDurationRun {
                    end_sample,
                    end_tick,
                    ticks,
                })
                .map_err(|error| error.error)?;
        }
    }
    fn build_plan(&mut self) -> Result<EncodedEditPlan> {
        let scan = &self.scan;
        let media_start = i128::from(scan.entry.media_time);
        let presentation_end = scan.end;
        let edit_ticks = presentation_end
            .checked_sub(media_start)
            .ok_or(Error::Overflow)?;
        let anchor = scan
            .leading_video
            .and_then(|video| video.overlapping_sync())
            .or(scan.anchor)
            .ok_or(Error::Unsupported(
                "encoded edit has no presentation anchor",
            ))?;
        let mut end = presentation_end;
        let timing = match scan.clock {
            FrameClock::Dts { scale, duration } => {
                let demux_end = end
                    .min(scan.source_end)
                    .checked_sub(anchor)
                    .ok_or(Error::Overflow)?;
                i64::try_from(demux_end).map_err(|_| Error::Overflow)?;
                EditTiming::FixedAudio {
                    frame: duration
                        .ok_or(Error::Internal("DTS edit has no frame clock"))?
                        .get(),
                    trim_scale: scale,
                }
            }
            FrameClock::Dolby => {
                if end != scan.source_end {
                    return Err(Error::Unsupported(
                        "encoded Dolby edit must end at source end",
                    ));
                }
                EditTiming::FixedAudio {
                    frame: DOLBY_SAMPLE_TICKS,
                    trim_scale: 1,
                }
            }
            FrameClock::Aac => EditTiming::FixedAudio {
                frame: AAC_SAMPLE_TICKS,
                trim_scale: 1,
            },
            FrameClock::Opus {
                first, first_tick, ..
            } => {
                if media_start >= scan.source_end {
                    return Err(Error::Invalid("Opus edit starts after the last sample"));
                }
                let durations =
                    std::mem::replace(&mut self.opus_durations, BudgetVec::new(&self.pool));
                EditTiming::Opus(OpusTiming::shared(
                    &self.pool, first, first_tick, durations,
                )?)
            }
            FrameClock::Video => {
                end = anchor.checked_add(edit_ticks).ok_or(Error::Overflow)?;
                // Reordered non-sync packets beyond a zero-origin edit can still be
                // needed to decode the complete edit.
                let keeps_reordered_tail = scan.view == EncodedEditView::RangePlayback
                    && anchor == 0
                    && end == scan.source_end
                    && !scan.sync_after_edit;
                if scan.leading_video.is_none()
                    && !keeps_reordered_tail
                    && scan.maximum_cts.is_some_and(|x| x >= end)
                {
                    return Err(Error::Unsupported(
                        "encoded video tail selection not established",
                    ));
                }
                EditTiming::Video
            }
        };
        let span = match &scan.leading_video {
            Some(video) => video.span(anchor, edit_ticks, scan.count)?,
            None => DecodeSpan {
                anchor,
                prefix: 0,
                last: scan.count,
                seek_offset: 0,
            },
        };
        Ok(EncodedEditPlan {
            source_table: self.context.table.raw().clone(),
            source_edit: self.context.edits.raw().clone(),
            entry: scan.entry,
            edit_ordinal: self.edit_ordinal,
            media_base: self.context.media_base,
            movie_base: self.context.movie_base,
            anchor: span.anchor,
            end,
            source_end: scan.source_end,
            presentation_end,
            count: scan.count,
            timing,
            video_prefix: span.prefix,
            video_last: span.last,
            video_seek_offset: span.seek_offset,
            dependency_table: scan.dependency_table,
            recovery: self.recovery.take(),
        })
    }
    /// Takes the plan once [`poll`](Self::poll) returned `Ready`; `Error::Invalid`
    /// before that. Later polls return `End`.
    pub fn take(
        &mut self,
        input: &mut InputCursor,
        cancel: &AtomicBool,
    ) -> Result<EncodedEditPlan> {
        if let Some(e) = self.failed {
            return Err(e);
        }
        if let Err(e) = self.check(input, &mut WorkBudget::new(0), cancel) {
            self.failed = Some(e);
            self.result = None;
            return Err(e);
        }
        let result = self
            .result
            .take()
            .ok_or(Error::Invalid("encoded edit plan not ready"))?;
        self.stage = EditStage::Taken;
        Ok(result)
    }
}
