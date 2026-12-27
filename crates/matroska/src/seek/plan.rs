//! Bounded format policy planning over validated source Cue positions.
//! A plan is not a SeekReceipt. Range resolution, RAP validation and replay must
//! complete on the reader's sole core InputCursor before any receipt is emitted.
use super::Cue;
use crate::configuration::Configuration;
use crate::step::{ParseStep, check};
use crate::timing::BlockTiming;
use crate::track::Track;
use crate::{Error, Result};
use std::num::NonZeroU64;
use std::sync::atomic::AtomicBool;
use triergon_core::{Rounding, Time, TimeBase, WorkBudget};

#[derive(Clone, Copy, Debug)]
pub(crate) struct ScanPlan {
    pub start: u64,
    pub stop: Option<u64>,
    pub target_ns: i64,
    /// Without a keyframe at or before the target, land on the first one after it.
    pub allow_first_after_target: bool,
    /// Without a keyframe at or before the negative target, look again at zero first.
    pub allow_first_after_negative_preroll: bool,
    pub replay_whole_cluster: bool,
}
#[derive(Clone, Copy, Debug)]
pub(crate) enum LandingPlan {
    Cue {
        cue: Cue,
        whole_cluster: bool,
        scan_after_validation: Option<ScanPlan>,
    },
    Scan(ScanPlan),
}
#[derive(Clone, Copy, Debug)]
pub(crate) struct SeekPlan {
    pub requested_ns: i64,
    pub discard_until_ns: i64,
    pub preroll_ns: u64,
    pub subtitle_recovery_delay_ns: u64,
    pub landing: LandingPlan,
}

/// Which audio a playback seek replays from before its landing for subtitles.
#[derive(Clone, Copy, Debug)]
pub(crate) enum RecoveryAudio {
    /// Every packet that overlaps the recovered span.
    Overlap,
    /// Whole Blocks, by their place on another clock.
    Blocks(&'static BlockClock),
}

/// A clock that places whole Blocks against a cutoff in its own ticks.
#[derive(Debug)]
pub(crate) struct BlockClock {
    /// How far a track's audio lags its Block timestamps, in nanoseconds.
    pub delay_ns: fn(&Track, NonZeroU64) -> Result<u64>,
    /// The cutoff for a landing time in nanoseconds, the landing track's CodecDelay
    /// and the longest audio lag.
    pub cutoff_ticks: fn(i64, u64, u64, NonZeroU64) -> Result<i64>,
    /// Whether a Block starts at or after the cutoff.
    pub keeps_block: fn(BlockTiming, i64) -> Result<bool>,
}

impl RecoveryAudio {
    pub(crate) fn delay_ns(self, track: &Track, scale_ns: NonZeroU64) -> Result<u64> {
        match self {
            Self::Overlap => Ok(track.codec_delay_ns),
            Self::Blocks(clock) => (clock.delay_ns)(track, scale_ns),
        }
    }
}
impl PartialEq for RecoveryAudio {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Overlap, Self::Overlap) => true,
            (Self::Blocks(a), Self::Blocks(b)) => std::ptr::eq(*a, *b),
            _ => false,
        }
    }
}

#[derive(Debug)]
enum Phase {
    Preroll,
    Clock,
    Index,
    Stop(Cue),
    Done(SeekPlan),
}
#[derive(Debug)]
pub(crate) struct SeekPlanJob {
    configuration: Configuration,
    track: usize,
    requested: i64,
    preroll: bool,
    recovery_audio: RecoveryAudio,
    scale: NonZeroU64,
    first_cluster: u64,
    phase: Phase,
    at: usize,
    roll: u64,
    subtitle_tracks: bool,
    audio_delay_ns: u64,
    target: i64,
    target_ticks: i128,
    requested_ticks: i128,
    first: Option<Cue>,
    best: Option<Cue>,
    track_count: usize,
    before: usize,
    // The nearest Clusters that Cues after the target point into.
    later: [Option<u64>; 2],
    failed: bool,
}
impl SeekPlanJob {
    // Preserve every source Cue without sorting. For equal-time references in
    // different Clusters, replay starts at the earliest physical Cluster, matching
    // the observed native cross-Cluster suffix. This is an explicit format replay
    // policy, not a claim about native index internals or a normative tie winner.
    // Equal-Cluster reference ordering is source order and not otherwise proven.
    pub(crate) fn new(
        configuration: Configuration,
        track: usize,
        requested: i64,
        preroll: bool,
        scale: NonZeroU64,
        first_cluster: u64,
        recovery_audio: RecoveryAudio,
    ) -> Result<Self> {
        super::landing_track(configuration.tracks(), track)?;
        Ok(Self {
            configuration,
            track,
            requested,
            preroll,
            recovery_audio,
            scale,
            first_cluster,
            phase: Phase::Preroll,
            at: 0,
            roll: 0,
            subtitle_tracks: false,
            audio_delay_ns: 0,
            target: 0,
            target_ticks: 0,
            requested_ticks: 0,
            first: None,
            best: None,
            track_count: 0,
            before: 0,
            later: [None; 2],
            failed: false,
        })
    }
    pub(crate) fn step(
        &mut self,
        cues: &[Cue],
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<SeekPlan>> {
        if self.failed {
            return Err(Error::Closed);
        }
        let result = self.advance(cues, work, cancel);
        if result.is_err() {
            self.failed = true;
        }
        result
    }
    fn advance(
        &mut self,
        cues: &[Cue],
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<SeekPlan>> {
        loop {
            check(cancel)?;
            if let Phase::Done(result) = self.phase {
                return Ok(ParseStep::Event(result));
            }
            if !work.try_charge(1) {
                return Ok(ParseStep::Yield);
            }
            match self.phase {
                Phase::Preroll => {
                    if self.preroll && self.at < self.configuration.tracks().len() {
                        let track = &self.configuration.tracks()[self.at];
                        self.roll = self.roll.max(track.seek_preroll_ns);
                        self.subtitle_tracks |= track.kind == Track::SUBTITLE;
                        if track.kind == Track::AUDIO && track.sample_rate != 0.0 {
                            self.audio_delay_ns = self
                                .audio_delay_ns
                                .max(self.recovery_audio.delay_ns(track, self.scale)?);
                        }
                        self.at += 1;
                    } else {
                        self.phase = Phase::Clock;
                    }
                }
                Phase::Clock => {
                    // Preserve the checked i64 target view. Exact rescale
                    // itself uses core Time/TimeBase, including negative floor.
                    self.target = i64::try_from(i128::from(self.requested) - i128::from(self.roll))
                        .map_err(|_| Error::Overflow)?;
                    let delay = Time::new(
                        i128::from(self.configuration.tracks()[self.track].codec_delay_ns),
                        1_000_000_000,
                    )?;
                    let base = TimeBase::new(self.scale.get(), 1_000_000_000)?;
                    self.target_ticks = Time::new(i128::from(self.target), 1_000_000_000)?
                        .checked_add(delay)?
                        .to_ticks(base, Rounding::Floor)?;
                    self.requested_ticks = Time::new(i128::from(self.requested), 1_000_000_000)?
                        .checked_add(delay)?
                        .to_ticks(base, Rounding::Floor)?;
                    self.at = 0;
                    self.phase = Phase::Index;
                }
                Phase::Index => {
                    if self.at == cues.len() {
                        let allow_first_after_target = self.preroll && self.requested >= 0;
                        let cue = self.best.or_else(|| {
                            self.first.filter(|cue| {
                                self.preroll && i128::from(cue.ticks) <= self.requested_ticks
                            })
                        });
                        let Some(cue) = cue else {
                            self.finish(LandingPlan::Scan(ScanPlan {
                                start: self.first_cluster,
                                stop: None,
                                target_ns: self.target,
                                allow_first_after_target,
                                allow_first_after_negative_preroll: self.preroll && self.target < 0,
                                replay_whole_cluster: self.preroll,
                            }));
                            continue;
                        };
                        self.at = 0;
                        self.phase = Phase::Stop(cue);
                        continue;
                    }
                    let cue = cues[self.at];
                    self.at += 1;
                    if cue.track != self.configuration.tracks()[self.track].number {
                        continue;
                    }
                    self.track_count += 1;
                    if self.first.is_none_or(|old| {
                        cue.ticks < old.ticks
                            || (cue.ticks == old.ticks && cue.cluster < old.cluster)
                    }) {
                        self.first = Some(cue);
                    }
                    // Never rescale unselected extreme CueTimes into i64 ns.
                    if i128::from(cue.ticks) <= self.target_ticks {
                        self.before += 1;
                        if self.best.is_none_or(|old| {
                            cue.ticks > old.ticks
                                || (cue.ticks == old.ticks && cue.cluster <= old.cluster)
                        }) {
                            self.best = Some(cue);
                        }
                    }
                }
                Phase::Stop(cue) => {
                    let tail_gap = self.preroll
                        && self.before == self.track_count
                        && i128::from(cue.ticks) < self.target_ticks;
                    if self.preroll {
                        let scan = tail_gap.then_some(ScanPlan {
                            start: cue.cluster,
                            stop: None,
                            target_ns: self.target,
                            allow_first_after_target: false,
                            allow_first_after_negative_preroll: false,
                            replay_whole_cluster: true,
                        });
                        self.finish(LandingPlan::Cue {
                            cue,
                            whole_cluster: true,
                            scan_after_validation: scan,
                        });
                        continue;
                    }
                    if self.at == cues.len() {
                        // Every audio Block is a landing, also those before the later
                        // Cue's in its Cluster, so audio is scanned through that Cluster.
                        let audio = self.configuration.tracks()[self.track].kind == Track::AUDIO;
                        let stop = self.later[usize::from(audio)];
                        self.finish(LandingPlan::Cue {
                            cue,
                            whole_cluster: false,
                            scan_after_validation: Some(ScanPlan {
                                start: cue.cluster,
                                stop,
                                target_ns: self.target,
                                allow_first_after_target: false,
                                allow_first_after_negative_preroll: false,
                                replay_whole_cluster: false,
                            }),
                        });
                        continue;
                    }
                    let next = cues[self.at];
                    self.at += 1;
                    if next.track == cue.track
                        && i128::from(next.ticks) > self.target_ticks
                        && next.cluster > cue.cluster
                    {
                        let mut cluster = next.cluster;
                        for slot in &mut self.later {
                            match slot {
                                None => {
                                    *slot = Some(cluster);
                                    break;
                                }
                                Some(near) if *near == cluster => break,
                                Some(near) if *near > cluster => std::mem::swap(near, &mut cluster),
                                Some(_) => {}
                            }
                        }
                    }
                }
                Phase::Done(result) => return Ok(ParseStep::Event(result)),
            }
        }
    }
    fn finish(&mut self, landing: LandingPlan) {
        self.phase = Phase::Done(SeekPlan {
            requested_ns: self.requested,
            discard_until_ns: self.requested,
            preroll_ns: self.roll,
            subtitle_recovery_delay_ns: if self.subtitle_tracks {
                self.audio_delay_ns
            } else {
                0
            },
            landing,
        });
    }
}

crate::storage::usage::storage!(SeekPlanJob, |s| [s.configuration]);

#[cfg(test)]
mod tests;
