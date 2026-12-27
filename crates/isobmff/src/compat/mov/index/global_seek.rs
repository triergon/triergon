//! The backward seek of every track of a movie.
use super::{
    SeekLanding, SeekLimits,
    track_seek::{Context, IndexSeek},
};
use crate::{
    BuildStatus,
    compat::mov::{
        clocks::MediaClock,
        cursor::{
            CompleteSource, DemuxTrack, PacketCursor, PacketSource, ResumePoint, TrackResume,
        },
        encoded_edits::EncodedEditPlan,
    },
    seek::OpusRecoverySeek,
};
use std::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};
use triergon_core::{Budget, BudgetVec, Error, Result, Rounding, TimeBase, WorkBudget};

/// A backward seek on every track as FFmpeg's MOV demuxer does it: seeks the
/// reference track's checked index, then each other track to the selected
/// entry's timestamp, not the requested one or the entry's file position. The
/// timestamp is converted to each track's demux time base, rounding to nearest with
/// ties away from zero.
#[derive(Debug)]
pub struct GlobalSeekJob<'a> {
    setup: GlobalSeekSetup<'a>,
    anchors: BudgetVec<ResumePoint>,
    /// Each track's packet state at its anchor, when its seek kept one.
    resumes: BudgetVec<Option<TrackResume<'a>>>,
    scanned: u64,
    stage: GlobalStage<'a>,
}
/// What a global seek works over, settled before it is polled.
#[derive(Debug)]
struct GlobalSeekSetup<'a> {
    pool: Budget,
    tracks: BudgetVec<DemuxTrack<'a>>,
    media: &'a [Range<u64>],
    limits: SeekLimits,
    source: CompleteSource<'a>,
    reference_index: usize,
    reference_base: TimeBase,
    opus_track: Option<usize>,
}
/// Where a global seek stands. A track's seek is boxed: it is several kilobytes, and
/// the global job moves whole when it is built, returned and finished.
// Only `Failed` is small; boxing the landing would allocate once more per seek.
#[expect(
    clippy::large_enum_variant,
    reason = "Reuse the inline track search for each track in a seek"
)]
#[derive(Debug)]
enum GlobalStage<'a> {
    /// Seeking the reference track.
    Reference(Box<IndexSeek<'a>>),
    /// The reference track has landed; the other tracks are sought from track `at` on.
    Tracks {
        reference: SeekLanding,
        at: usize,
        step: TrackStep<'a>,
    },
    Failed(Error),
}
/// What a global seek does on track `at` once the reference track has landed.
#[derive(Debug)]
enum TrackStep<'a> {
    /// Starting the track's seek.
    Start,
    Seek(Box<IndexSeek<'a>>),
    /// Finding the decoder recovery point of the secondary Opus track.
    OpusRecovery(Box<OpusRecoverySeek<'a>>),
    /// Every track has landed.
    Done,
}
/// A finished global seek: the reference track's landing and where each track
/// resumes.
#[derive(Debug)]
pub struct GlobalSeekPlan<'a> {
    setup: GlobalSeekSetup<'a>,
    reference: SeekLanding,
    anchors: BudgetVec<ResumePoint>,
    /// Every track's packet state at its anchor, when all were kept.
    resumes: Option<BudgetVec<TrackResume<'a>>>,
}
impl<'a> GlobalSeekJob<'a> {
    /// A seek of all `tracks` to `timestamp` on the track with ID `track_id`.
    /// `Error::Unsupported` when the tracks' demux time bases differ (see
    /// [`with_source`](Self::with_source)) and
    /// for `i64::MIN`; `Error::Invalid` for an absent or repeated track ID.
    pub fn new_complete_source(
        pool: &Budget,
        tracks: &[DemuxTrack<'a>],
        media: &'a [Range<u64>],
        track_id: u32,
        timestamp: i64,
        limits: SeekLimits,
    ) -> Result<Self> {
        let source = CompleteSource::default();
        Self::build::<true>(pool, tracks, media, (track_id, timestamp), limits, source)
    }

    /// A seek to `reference`, a track ID and a timestamp, over the tracks that `source`
    /// selects. The other tracks seek to the landing's timestamp converted to their own
    /// demux time base, and an edited track aligns it to its plan.
    pub fn with_source(
        pool: &Budget,
        tracks: &[DemuxTrack<'a>],
        media: &'a [Range<u64>],
        reference: (u32, i64),
        limits: SeekLimits,
        source: CompleteSource<'a>,
    ) -> Result<Self> {
        Self::build::<false>(pool, tracks, media, reference, limits, source)
    }

    /// With `SAME_BASE`, refuses tracks whose demux time base differs from the reference
    /// track's.
    fn build<const SAME_BASE: bool>(
        pool: &Budget,
        tracks: &[DemuxTrack<'a>],
        media: &'a [Range<u64>],
        (track_id, timestamp): (u32, i64),
        limits: SeekLimits,
        source: CompleteSource<'a>,
    ) -> Result<Self> {
        let selection = source.tracks;
        selection.require_tracks(tracks.len())?;
        if source
            .edits
            .is_some_and(|plans| plans.len() != tracks.len())
        {
            return Err(Error::Invalid("encoded edit track coverage"));
        }
        let maximum = limits.index.packets.max_tracks.min(64);
        if tracks.len() > maximum {
            return Err(Error::Policy("packet track count"));
        }
        let reference_index = tracks
            .iter()
            .position(|t| t.track_id == track_id)
            .filter(|&at| selection.includes(at))
            .ok_or(Error::Invalid("seek reference track absent"))?;
        let base = MediaClock::from_source(tracks[reference_index].media_base)?.demux_base;
        let mut owned = BudgetVec::new(pool);
        owned.try_reserve_exact(tracks.len())?;
        let mut anchors = BudgetVec::new(pool);
        anchors.try_reserve_exact(tracks.len())?;
        let mut resumes = BudgetVec::new(pool);
        resumes.try_reserve_exact(tracks.len())?;
        for (i, track) in tracks.iter().enumerate() {
            if tracks[..i].iter().any(|t| t.track_id == track.track_id) {
                return Err(Error::Invalid("duplicate seek track"));
            }
            if selection.includes(i) {
                let track_base = MediaClock::from_source(track.media_base)?.demux_base;
                if SAME_BASE && track_base != base {
                    return Err(Error::Unsupported("global seek across unequal time bases"));
                }
            }
            owned.try_push(*track).map_err(|e| e.error)?;
            anchors
                .try_push(ResumePoint {
                    track_id: track.track_id,
                    occurrence: 0,
                })
                .map_err(|e| e.error)?;
            resumes.try_push(None).map_err(|e| e.error)?;
        }
        let setup = GlobalSeekSetup {
            pool: pool.clone(),
            tracks: owned,
            media,
            limits,
            source,
            reference_index,
            reference_base: base,
            opus_track: None,
        };
        let mut child = Box::new(IndexSeek::build(
            setup.track_context(reference_index),
            timestamp,
        )?);
        child.keep_resume = setup.source.tracks.is_all();
        Ok(Self {
            setup,
            anchors,
            resumes,
            scanned: 0,
            stage: GlobalStage::Reference(child),
        })
    }
    /// Use a secondary regular Opus track's source roll groups for decoder
    /// recovery. Select this before the seek lands on the reference track.
    pub fn with_opus_recovery(mut self, track_id: u32) -> Result<Self> {
        let setup = &mut self.setup;
        if !matches!(self.stage, GlobalStage::Reference(_)) || setup.opus_track.is_some() {
            return Err(Error::Invalid(
                "Opus recovery must be selected before the seek",
            ));
        }
        let at = setup
            .tracks
            .as_slice()
            .iter()
            .position(|track| track.track_id == track_id)
            .filter(|&at| at != setup.reference_index && setup.source.tracks.includes(at))
            .ok_or(Error::Invalid("missing secondary Opus track"))?;
        setup.opus_edit(at)?.opus_roll_scope()?;
        setup.opus_track = Some(at);
        Ok(self)
    }
    /// Advances the seek, track by track; failures are sticky. Fails as
    /// [`IndexCursor::poll`](super::IndexCursor::poll) does for any track, with `Error::Policy` when the
    /// entries read across tracks pass the index limit, or with
    /// `Error::Unsupported` when a landing needs a key that is unavailable.
    pub fn poll(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<BuildStatus> {
        if let GlobalStage::Failed(error) = self.stage {
            return Err(error);
        }
        let result = self.poll_inner(work, cancel);
        if let Err(error) = result {
            self.stage = GlobalStage::Failed(error);
        }
        result
    }
    fn poll_inner(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<BuildStatus> {
        let setup = &self.setup;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            match &mut self.stage {
                GlobalStage::Failed(error) => return Err(*error),
                GlobalStage::Reference(child) => {
                    if child.poll(work, cancel)? == BuildStatus::Yield || !work.try_charge(1) {
                        return Ok(BuildStatus::Yield);
                    }
                    // The landing and the packet state are taken in place: the state
                    // is kilobytes, and an extra move of it costs more than the seek.
                    let (landing, resume) = child.take_landing()?;
                    self.scanned = scanned(self.scanned, &landing, setup.limits)?;
                    let at = setup.reference_index;
                    self.anchors.as_mut_slice()[at].occurrence = landing.selected.ordinal;
                    self.resumes.as_mut_slice()[at] = resume;
                    self.stage = GlobalStage::Tracks {
                        reference: landing,
                        at: 0,
                        step: TrackStep::Start,
                    };
                }
                GlobalStage::Tracks {
                    reference,
                    at,
                    step,
                } => match step {
                    TrackStep::Done => return Ok(BuildStatus::Ready),
                    TrackStep::OpusRecovery(recovery) => {
                        let Some(landing) = recovery.poll(work, cancel)? else {
                            return Ok(BuildStatus::Yield);
                        };
                        self.anchors.as_mut_slice()[*at].occurrence = setup
                            .opus_edit(*at)?
                            .opus_occurrence(landing.first_sample)?;
                        reference.opus_recovery = Some(landing);
                        *at += 1;
                        *step = TrackStep::Start;
                    }
                    TrackStep::Seek(child) => {
                        if child.poll(work, cancel)? == BuildStatus::Yield || !work.try_charge(1) {
                            return Ok(BuildStatus::Yield);
                        }
                        let (landing, resume) = child.take_landing()?;
                        self.scanned = scanned(self.scanned, &landing, setup.limits)?;
                        if setup.opus_track == Some(*at) {
                            let sample = &landing.selected.occurrence.source;
                            let edit = setup.opus_edit(*at)?;
                            if landing.selected.ordinal != edit.opus_occurrence(sample.ordinal)? {
                                return Err(Error::Invalid("Opus seek occurrence order"));
                            }
                            let track = setup.tracks.as_slice()[*at];
                            *step = TrackStep::OpusRecovery(OpusRecoverySeek::new(
                                &setup.pool,
                                track.track_id,
                                track.table,
                                track.media_base,
                                edit.opus_roll_scope()?,
                                sample,
                            )?);
                        } else {
                            self.anchors.as_mut_slice()[*at].occurrence = landing.selected.ordinal;
                            self.resumes.as_mut_slice()[*at] = resume;
                            *at = at.checked_add(1).ok_or(Error::Overflow)?;
                            *step = TrackStep::Start;
                        }
                    }
                    TrackStep::Start => {
                        if !work.try_charge(1) {
                            return Ok(BuildStatus::Yield);
                        }
                        if *at == setup.tracks.len() {
                            *step = TrackStep::Done;
                            return Ok(BuildStatus::Ready);
                        }
                        if *at == setup.reference_index || !setup.source.tracks.includes(*at) {
                            *at = at.checked_add(1).ok_or(Error::Overflow)?;
                            continue;
                        }
                        let selected = &reference.selected;
                        let recovering_opus = setup.opus_track == Some(*at);
                        let track = setup.tracks.as_slice()[*at];
                        let base = MediaClock::from_source(track.media_base)?.demux_base;
                        let timestamp = if recovering_opus {
                            let pts = selected
                                .occurrence
                                .demux
                                .pts
                                .ok_or(Error::Invalid("missing video landing PTS"))?;
                            setup.opus_edit(*at)?.opus_seek_timestamp(
                                pts,
                                setup.reference_base,
                                base,
                            )?
                        } else {
                            let timestamp = setup.reference_base.rescale(
                                selected.timestamp,
                                base,
                                Rounding::NearestAway,
                            )?;
                            match setup.source.edits.and_then(|plans| plans[*at].as_ref()) {
                                Some(edit) => edit.align_seek_timestamp(timestamp, base)?,
                                None => timestamp,
                            }
                        };
                        // If a secondary track has no preceding sync sample, replay
                        // its verified non-sync prefix from the beginning.
                        let mut child =
                            Box::new(IndexSeek::build(setup.track_context(*at), timestamp)?);
                        child.allow_initial_prefix = true;
                        child.keep_resume = setup.source.tracks.is_all() && !recovering_opus;
                        *step = TrackStep::Seek(child);
                    }
                },
            }
        }
    }
    /// The plan of a ready seek; `Error::Invalid` before it is ready.
    // Returning the plan from poll adds 2.7% on a global seek.
    pub fn finish(self) -> Result<GlobalSeekPlan<'a>> {
        let reference = match self.stage {
            GlobalStage::Tracks {
                reference,
                step: TrackStep::Done,
                ..
            } => reference,
            GlobalStage::Failed(error) => return Err(error),
            _ => return Err(Error::Invalid("global seek plan not ready")),
        };
        let setup = self.setup;
        let mut anchors = self.anchors;
        let mut resumes = self.resumes;
        setup.source.tracks.retain(&mut anchors);
        let resumes = if resumes.as_slice().iter().all(Option::is_some) {
            let mut kept = BudgetVec::new(&setup.pool);
            kept.try_reserve_exact(resumes.len())?;
            for resume in resumes.as_mut_slice() {
                kept.try_push(resume.take().ok_or(Error::Invalid("seek resume"))?)
                    .map_err(|e| e.error)?;
            }
            Some(kept)
        } else {
            None
        };
        Ok(GlobalSeekPlan {
            setup,
            reference,
            anchors,
            resumes,
        })
    }
}
/// Adds the entries read for `landing`, within the global index entry limit.
fn scanned(scanned: u64, landing: &SeekLanding, limits: SeekLimits) -> Result<u64> {
    let scanned = scanned
        .checked_add(landing.scanned_entries)
        .ok_or(Error::Overflow)?;
    crate::require_count(
        scanned,
        limits.index.max_entries,
        "MOV seek index entry count",
    )?;
    Ok(scanned)
}
impl<'a> GlobalSeekSetup<'a> {
    fn track_context(&self, at: usize) -> Context<'a> {
        Context {
            pool: self.pool.clone(),
            track: self.tracks.as_slice()[at],
            media: self.media,
            limits: self.limits,
            encoded_edits: self.source.edits.map(|plans| &plans[at..at + 1]),
        }
    }
    fn opus_edit(&self, at: usize) -> Result<&'a EncodedEditPlan> {
        self.source
            .edits
            .and_then(|plans| plans[at].as_ref())
            .ok_or(Error::Unsupported("Opus recovery needs an Opus edit"))
    }
}
impl<'a> GlobalSeekPlan<'a> {
    /// Selection and fallback for the requested reference track, in its demux clock.
    pub fn landing(&self) -> &SeekLanding {
        &self.reference
    }
    /// Where each yielded track resumes, in catalogue order.
    pub fn anchors(&self) -> &[ResumePoint] {
        self.anchors.as_slice()
    }
    /// A packet cursor over the tracks that starts each at its anchor, from the
    /// packet state its seek kept where it can and by replay otherwise.
    pub fn cursor(&self) -> Result<PacketCursor<'a>> {
        // Start where each track's seek left its packet state, as a replay from
        // the beginning would reach it.
        if let Some(resumes) = &self.resumes {
            return PacketCursor::from_track_resumes(
                &self.setup.pool,
                resumes.as_slice(),
                self.setup.media,
                self.setup.limits.index.packets,
            );
        }
        PacketCursor::with_source(
            &self.setup.pool,
            self.setup.tracks.as_slice(),
            self.setup.media,
            self.setup.limits.index.packets,
            PacketSource::Complete(self.setup.source),
        )?
        .resume_at(self.anchors.as_slice())
    }
}
