//! Range playback of a complete MP4 source in the MOV demux view, planned from the
//! borrowed sample tables with one head per track.

use super::{
    ClockChoice, Mp4DemuxSeekRequest, Output, Player, PlayerPolicy, Progress, Selection, TrackKey,
    mp4_demux_seek::demux_global_seek,
};
use crate::{
    Engine, Result, Source, SourceOwner,
    engine::Mp4RangeLanding,
    mp4::open::Movie,
    mp4::plan::{Mp4IndexJob, PlanLimits},
};
use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, Error, InputCursor, Time, WorkBudget};
use triergon_isobmff::{
    BuildStatus, CursorStatus,
    compat::mov::{
        clock::MediaClock,
        edits::EncodedEditPlan,
        packets::PacketCursor,
        seek::{GlobalSeekJob, RangeSeekJob, SeekLanding},
    },
};

type Edits<'a> = &'a [Option<EncodedEditPlan>];

/// Prepares range playback of a completely opened movie: checks every sample
/// extent and every packet the demux view projects before any data is delivered.
#[derive(Debug)]
pub struct Mp4RangeOpen<'a> {
    movie: &'a Movie,
    edits: Option<Edits<'a>>,
    media_tracks_only: bool,
    index: Mp4IndexJob<'a>,
}

impl<'a> Mp4RangeOpen<'a> {
    /// Range playback of every track of `movie`, with `edits` the encoded edit plans in
    /// source track order.
    pub fn new(movie: &'a Movie, edits: Option<Edits<'a>>, limits: PlanLimits) -> Result<Self> {
        Self::open(movie, edits, limits, false)
    }

    /// Prepare media playback with container data tracks excluded from edit
    /// projection, packet delivery and seeks. Sample extent checks cover every
    /// source track. Edit plans retain their original source track ordinals.
    pub fn for_media(
        movie: &'a Movie,
        edits: Option<Edits<'a>>,
        limits: PlanLimits,
    ) -> Result<Self> {
        Self::open(movie, edits, limits, true)
    }

    fn open(
        movie: &'a Movie,
        edits: Option<Edits<'a>>,
        limits: PlanLimits,
        media_tracks_only: bool,
    ) -> Result<Self> {
        Ok(Self {
            movie,
            edits,
            media_tracks_only,
            index: Mp4IndexJob::for_range(movie, edits, limits, media_tracks_only)?,
        })
    }

    /// Indexes within `work`, and returns whether the index is complete.
    pub fn poll(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<bool> {
        self.index.poll(work, cancel)
    }

    /// Move the source and input from the same open transaction into playback.
    pub fn finish<S: Source>(
        self,
        input: InputCursor,
        source: SourceOwner<S>,
        maximum_packet: usize,
        selection: Selection,
        policy: PlayerPolicy,
    ) -> Result<Mp4RangePlayer<'a, S>> {
        if !input.capabilities().random_access {
            return Err(Error::Unsupported("MP4 range playback needs random access"));
        }
        let (plan, mut cursor, duration_us) = self.index.finish_demux_range()?;
        // Leave space for packet/input staging and selection validation.
        // The fact vector grows over at most `MAXIMUM_TRACKS` tracks, including its
        // old allocation during a growth step.
        let fact_bytes = 2 * crate::MAXIMUM_TRACKS * size_of::<crate::engine::TrackFact>();
        if input.budget().available() < maximum_packet.saturating_mul(2).max(fact_bytes) {
            cursor.discard_seek_checkpoints();
        }
        let engine = Engine::mp4(input, plan, maximum_packet)?;
        let mut player = Player::new_direct(engine, source, selection, policy)?;
        player.set_clock_view(ClockChoice::Demux)?;
        Ok(Mp4RangePlayer {
            movie: self.movie,
            edits: self.edits,
            media_tracks_only: self.media_tracks_only,
            cursor,
            player,
            duration_us,
        })
    }
}

/// Plays a complete MP4 source by byte ranges into one caller-owned output slot.
/// Packets come in the demux view's order with its clocks, computed from the
/// checked tables; payload reads, generations and delivery are the [`Player`]'s.
#[derive(Debug)]
pub struct Mp4RangePlayer<'a, S: Source> {
    movie: &'a Movie,
    edits: Option<Edits<'a>>,
    media_tracks_only: bool,
    cursor: PacketCursor<'a>,
    player: Player<S>,
    duration_us: i64,
}

impl<'a, S: Source> Mp4RangePlayer<'a, S> {
    /// The presentation duration in microseconds.
    pub fn duration_us(&self) -> i64 {
        self.duration_us
    }

    /// Pauses or resumes delivery.
    pub fn pause(&mut self, paused: bool) -> Result<()> {
        self.player.pause(paused)
    }

    /// Whether `output` belongs to the current generation.
    pub fn current(&self, output: &Output) -> bool {
        self.player.current(output)
    }

    /// Let an input adapter release optional seek state when it needs the
    /// same pool for range I/O or a retained output.
    pub fn discard_seek_checkpoints(&mut self) -> bool {
        self.cursor.discard_seek_checkpoints()
    }

    /// Reads the next output into `output`, the caller's one slot, within `work`. After
    /// backpressure with an empty slot, it drops the seek checkpoints and tries once
    /// more.
    pub fn read_output(
        &mut self,
        output: &mut Option<Output>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Progress> {
        let result = self
            .player
            .read_output_inner(output, work, cancel, Some(&mut self.cursor))?;
        if matches!(result, Progress::Backpressure { .. })
            && output.is_none()
            && self.discard_seek_checkpoints()
        {
            return self
                .player
                .read_output_inner(output, work, cancel, Some(&mut self.cursor));
        }
        Ok(result)
    }

    /// Plan a seek from the same checked tables. This reads no payload and
    /// leaves the active generation and any pending input usable until apply.
    pub fn prepare_seek(&self, request: Mp4DemuxSeekRequest) -> Result<Mp4RangeSeekJob<'a>> {
        self.prepare_range_seek(request, None)
    }

    /// Seek with the selected regular Opus track's decoder preroll. Feed the
    /// resulting audio from the reported first sample and
    /// discard PCM before the video presentation landing.
    pub fn prepare_seek_with_opus_recovery(
        &self,
        request: Mp4DemuxSeekRequest,
        audio: u32,
    ) -> Result<Mp4RangeSeekJob<'a>> {
        if !self.player.selection.includes(TrackKey::Mp4(audio)) {
            return Err(Error::Invalid("Opus recovery requires selected audio"));
        }
        self.prepare_range_seek(request, Some(audio))
    }

    fn prepare_range_seek(
        &self,
        request: Mp4DemuxSeekRequest,
        opus_audio: Option<u32>,
    ) -> Result<Mp4RangeSeekJob<'a>> {
        let Some(Engine::Mp4(engine)) = self.player.engine.as_ref() else {
            return Err(Error::Closed);
        };
        let selected = engine.plan.track(request.video)?;
        if selected.snapshot.handler != *b"vide"
            || !selected.snapshot.enabled
            || !self.player.selection.includes(TrackKey::Mp4(request.video))
        {
            return Err(Error::Invalid(
                "demux seek requires a selected MP4 video track",
            ));
        }
        let base = MediaClock::from_source(selected.snapshot.base.require()?)?.demux_base;
        let checked = self.cursor.prepare_checked_range_seek(
            request.video,
            request.timestamp,
            request.limits,
        )?;
        let plan = if let Some(checked) = checked {
            let checked = match opus_audio {
                Some(audio) => checked.with_opus_recovery(audio)?,
                None => checked,
            };
            SeekPlan::Checked(checked)
        } else {
            let global =
                demux_global_seek(self.movie, self.edits, request, self.media_tracks_only)?;
            let global = match opus_audio {
                Some(audio) => global.with_opus_recovery(audio)?,
                None => global,
            };
            SeekPlan::Global {
                job: global,
                seed: self.cursor.fork_checked_replay()?,
                maximum_skipped: request.limits.max_replayed_occurrences,
            }
        };
        Ok(Mp4RangeSeekJob {
            scope: SeekScope {
                pool: self.player.pool.clone(),
                session: self.player.session,
                generation: self.player.generation,
                video: request.video,
                target: Time::from_ticks(i128::from(request.timestamp), base)?,
            },
            plan,
        })
    }

    /// Apply once. A zero-work yield keeps both the active source and command.
    pub fn apply_seek(
        &mut self,
        command: &mut Mp4RangeSeek<'a>,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        let scope = &command.scope;
        if !self.player.pool.same_pool(&scope.pool) {
            return Err(Error::ForeignPool);
        }
        if self.player.session != scope.session {
            return Err(Error::SourceMismatch);
        }
        if self.player.generation != scope.generation {
            return Err(Error::StaleGeneration {
                expected: self.player.generation,
                received: scope.generation,
            });
        }
        let replacement = command
            .cursor
            .as_mut()
            .ok_or(Error::Invalid("MP4 range seek command already applied"))?;
        let mut apply = |work: &mut WorkBudget| {
            self.player.apply_seek(
                TrackKey::Mp4(scope.video),
                scope.target,
                self.player.selection,
                Some(Mp4RangeLanding::DemuxCursor(command.offset)),
                work,
                cancel,
            )
        };
        let applied = match apply(work) {
            Err(Error::Backpressure { .. })
                if {
                    // Only the selection/fact allocation can return backpressure,
                    // before the engine starts the seek transaction.
                    let current = self.cursor.discard_seek_checkpoints();
                    replacement.discard_seek_checkpoints() || current
                } =>
            {
                apply(work)?
            }
            result => result?,
        };
        if applied {
            self.cursor = command
                .cursor
                .take()
                .ok_or(Error::Invalid("checked range seek cursor"))?;
        }
        Ok(applied)
    }
}

#[derive(Debug)]
struct SeekScope {
    pool: Budget,
    session: u64,
    generation: u64,
    video: u32,
    target: Time,
}

#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "the active seek is stepped inline"
)]
enum SeekPlan<'a> {
    Checked(RangeSeekJob<'a>),
    Global {
        job: GlobalSeekJob<'a>,
        seed: PacketCursor<'a>,
        maximum_skipped: u64,
    },
    Replay {
        cursor: PacketCursor<'a>,
        landing: SeekLanding,
    },
    Failed(Error),
}

/// Plans a range seek from the checked tables, within work budgets.
#[derive(Debug)]
pub struct Mp4RangeSeekJob<'a> {
    scope: SeekScope,
    plan: SeekPlan<'a>,
}

impl<'a> Mp4RangeSeekJob<'a> {
    /// Plans within `work`, and returns whether the plan is complete. A failure is
    /// final; it is `Limit` when the seek would replay more samples than its limits
    /// allow.
    pub fn poll(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<bool> {
        let result = self.poll_inner(work, cancel);
        if let Err(error) = result {
            self.plan = SeekPlan::Failed(error);
        }
        result
    }

    fn poll_inner(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<bool> {
        loop {
            let progress = match &mut self.plan {
                SeekPlan::Checked(job) => job.poll(work, cancel)?,
                SeekPlan::Global { job, .. } => job.poll(work, cancel)?,
                SeekPlan::Replay { cursor, .. } => {
                    return match cursor.poll(work, cancel)? {
                        CursorStatus::Ready => Ok(true),
                        CursorStatus::Yield => Ok(false),
                        CursorStatus::End => Err(Error::Invalid("MP4 range seek landed at end")),
                    };
                }
                SeekPlan::Failed(error) => return Err(*error),
            };
            if progress == BuildStatus::Yield || !work.try_charge(1) {
                return Ok(false);
            }
            let (cursor, landing) =
                match std::mem::replace(&mut self.plan, SeekPlan::Failed(Error::Closed)) {
                    SeekPlan::Checked(job) => job.finish()?,
                    SeekPlan::Global {
                        job,
                        seed,
                        maximum_skipped,
                    } => {
                        let plan = job.finish()?;
                        let skipped = plan.anchors().iter().try_fold(0u64, |count, anchor| {
                            count.checked_add(anchor.occurrence).ok_or(Error::Overflow)
                        })?;
                        if skipped > maximum_skipped {
                            return Err(Error::Limit {
                                requested: usize::try_from(skipped).map_err(|_| Error::Overflow)?,
                                maximum: usize::try_from(maximum_skipped)
                                    .map_err(|_| Error::Overflow)?,
                            });
                        }
                        (
                            seed.resume_checked_replay(plan.anchors())?,
                            plan.landing().clone(),
                        )
                    }
                    plan => {
                        self.plan = plan;
                        continue;
                    }
                };
            self.plan = SeekPlan::Replay { cursor, landing };
        }
    }

    /// The planned seek. Fails with the job's failure, or with `Invalid` before the plan
    /// is complete.
    pub fn finish(self) -> Result<Mp4RangeSeek<'a>> {
        let (cursor, landing) = match self.plan {
            SeekPlan::Replay { cursor, landing } => (cursor, landing),
            SeekPlan::Failed(error) => return Err(error),
            _ => return Err(Error::Invalid("MP4 range seek still pending")),
        };
        let offset = cursor
            .occurrence()
            .ok_or(Error::Invalid("MP4 range seek still pending"))?
            .source
            .range
            .start;
        Ok(Mp4RangeSeek {
            scope: self.scope,
            cursor: Some(cursor),
            landing,
            offset,
        })
    }
}

/// A planned range seek for [`Mp4RangePlayer::apply_seek`].
#[derive(Debug)]
pub struct Mp4RangeSeek<'a> {
    scope: SeekScope,
    cursor: Option<PacketCursor<'a>>,
    landing: SeekLanding,
    offset: u64,
}

impl Mp4RangeSeek<'_> {
    /// The index entry the seek lands on; the same as `landing`.
    pub fn receipt(&self) -> &SeekLanding {
        self.landing()
    }

    /// The index entry the seek lands on.
    pub fn landing(&self) -> &SeekLanding {
        &self.landing
    }

    /// The byte offset of the first sample the seek reads.
    pub fn start_offset(&self) -> u64 {
        self.offset
    }
}
