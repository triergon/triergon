//! Validates a cue target through the envelope reader. The referenced batch must
//! be valid before its random-access point can position a replay range.
use super::Cue;
use crate::configuration::Configuration;
use crate::ids::CLUSTER;
use crate::packet::batch::PacketBatchJob;
use crate::step::{ParseStep, Required, check};
use crate::{
    Error, Limits, Result, ebml,
    element::{
        BLOCK_GROUP, ClusterCheckpoint, ElementEvent, ElementReader, SIMPLE_BLOCK, TIMESTAMP,
        replay::ReplayLocation,
    },
};
use std::num::NonZeroU64;
use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, Rounding, Time, TimeBase, WorkBudget};

#[derive(Debug, Clone)]
pub(crate) struct ValidatedCue {
    pub actual_ns: i64,
    pub scanned_bytes: u64,
    pub location: ReplayLocation,
    pub replay_cluster_time: Option<u64>,
    // Proof about the fully validated target Cluster prefix, not Cue trust.
    pub unchanged_state_prefix: bool,
}
/// What the first packet of a Block says about the Cue.
#[derive(Clone, Copy, Debug)]
enum FirstPacket {
    Unread,
    /// It is the keyframe the Cue references.
    Landing,
    Other,
}
/// Why a validation stopped.
enum Refusal {
    /// The Cue does not describe the source.
    Cue(&'static str),
    Source(Error),
}
impl From<Error> for Refusal {
    fn from(error: Error) -> Self {
        Self::Source(error)
    }
}
#[derive(Debug)]
#[allow(
    clippy::large_enum_variant,
    reason = "the validating phase owns one bounded packet batch inline"
)]
enum Phase {
    Begin,
    Envelope,
    Batch {
        job: PacketBatchJob,
        location: ReplayLocation,
        first: FirstPacket,
    },
    Replay(ReplayLocation),
    Done(ValidatedCue),
}
#[derive(Debug)]
pub(crate) struct CueValidationJob {
    cue: Cue,
    configuration: Configuration,
    track: usize,
    scale: NonZeroU64,
    anchor: ClusterCheckpoint,
    limits: Limits,
    pool: Budget,
    whole_cluster: bool,
    phase: Phase,
    remaining: u64,
    wanted: i64,
    // Whether the Cue's Cluster has been entered, and where in it the Cue points.
    entered: bool,
    relative: Option<u64>,
    cluster_time: Option<u64>,
    blocks: u64,
    failed: bool,
    cue_refuted: bool,
    segment_data: u64,
    saw_state_change: bool,
}
/// A source Cue and the exact requested playback/replay target context.
#[derive(Debug)]
pub(crate) struct CueTarget {
    pub cue: Cue,
    pub track: usize,
    pub scale: NonZeroU64,
    pub anchor: ClusterCheckpoint,
    /// Offset of the Segment's payload, where Segment Positions count from.
    pub segment_data: u64,
    pub whole_cluster: bool,
}
impl CueValidationJob {
    #[inline(always)]
    pub(crate) fn new(
        target: CueTarget,
        configuration: Configuration,
        limits: Limits,
        pool: &Budget,
    ) -> Result<Self> {
        let CueTarget {
            cue,
            track,
            scale,
            anchor,
            segment_data,
            whole_cluster,
        } = target;
        if !configuration.belongs_to(pool) {
            return Err(Error::ForeignPool);
        }
        if super::landing_track(configuration.tracks(), track)?.number != cue.track {
            return Err(Error::Internal("cue/configuration track mismatch"));
        }
        Ok(Self {
            cue,
            configuration,
            track,
            scale,
            anchor,
            limits,
            pool: pool.clone(),
            whole_cluster,
            phase: Phase::Begin,
            remaining: limits.scan_bytes,
            wanted: 0,
            entered: false,
            relative: None,
            cluster_time: None,
            blocks: 0,
            failed: false,
            cue_refuted: false,
            segment_data,
            saw_state_change: false,
        })
    }
    pub(crate) fn cue(&self) -> Cue {
        self.cue
    }
    pub(crate) fn whole_cluster(&self) -> bool {
        self.whole_cluster
    }
    /// Whether the job failed because the Cue does not describe the source, rather
    /// than on the source itself. The Segment can then still be searched without it.
    pub(crate) fn cue_refuted(&self) -> bool {
        self.cue_refuted
    }
    /// Source bytes read so far.
    pub(crate) fn scanned_bytes(&self) -> u64 {
        self.limits.scan_bytes - self.remaining
    }
    fn step_batch(
        batch: &mut PacketBatchJob,
        configuration: &mut Configuration,
        saw_state_change: &mut bool,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<crate::packet::batch::TypedPacket>> {
        if let Some(change) = batch.take_configuration_change() {
            *saw_state_change = true;
            *configuration = change;
        }
        let step = batch.step(work, cancel)?;
        if matches!(&step, ParseStep::Event(packet)
            if packet.group.as_ref().is_some_and(|group| group.codec_state().is_some()))
        {
            *saw_state_change = true;
        }
        Ok(step)
    }
    pub(crate) fn step(
        &mut self,
        reader: &mut ElementReader,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<ValidatedCue>> {
        if self.failed {
            return Err(Error::Closed);
        }
        if !self.pool.same_pool(reader.budget()) {
            return Err(Error::ForeignPool);
        }
        if self.configuration.generation != reader.generation() {
            return Err(Error::StaleGeneration {
                expected: reader.generation(),
                received: self.configuration.generation,
            });
        }
        let result = reader
            .healthy_for_job(work, cancel)
            .map_err(Refusal::from)
            .and_then(|()| self.advance(reader, work, cancel))
            .map_err(|refusal| match refusal {
                Refusal::Cue(reason) => {
                    self.cue_refuted = true;
                    Error::Invalid(reason)
                }
                Refusal::Source(error) => {
                    // Until the Cluster's header is read, anything but a Cluster
                    // there is the Cue's error.
                    self.cue_refuted = !self.entered
                        && matches!(
                            error,
                            Error::Invalid(_)
                                | Error::Truncated
                                | Error::Overflow
                                | Error::Unsupported(_)
                                | Error::Limit { .. }
                        );
                    error
                }
            });
        crate::step::finish_job_step!(self, ParseStep, result)
    }
    fn advance(
        &mut self,
        reader: &mut ElementReader,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> std::result::Result<ParseStep<ValidatedCue>, Refusal> {
        loop {
            check(cancel)?;
            match &mut self.phase {
                Phase::Begin => {
                    if !work.try_charge(1) {
                        return Ok(ParseStep::Yield);
                    }
                    self.wanted = Time::from_ticks(
                        i128::from(self.cue.ticks),
                        TimeBase::new(self.scale.get(), 1_000_000_000)?,
                    )?
                    .checked_sub(Time::new(
                        i128::from(self.configuration.track(self.track)?.codec_delay_ns),
                        1_000_000_000,
                    )?)?
                    .to_nanoseconds(Rounding::Floor)?;
                    reader.begin_internal_cluster_range(&self.anchor, self.cue.cluster)?;
                    self.phase = Phase::Envelope;
                }
                Phase::Envelope => {
                    match reader.step_seek_operation(&mut self.remaining, work, cancel)? {
                        ParseStep::Event(ElementEvent::Start(header)) => {
                            if header.id != CLUSTER
                                || header.start != self.cue.cluster
                                || self.entered
                            {
                                return Err(Refusal::Cue(
                                    "cue target is not the requested Cluster",
                                ));
                            }
                            let end = header
                                .size
                                .map(|size| header.data.checked_add(size).ok_or(Error::Overflow))
                                .transpose()?;
                            self.relative = self
                                .cue
                                .relative
                                .map(|relative| {
                                    header.data.checked_add(relative).ok_or(Error::Overflow)
                                })
                                .transpose()?;
                            if self
                                .relative
                                .is_some_and(|p| end.is_some_and(|end| p >= end))
                            {
                                return Err(Refusal::Cue("cue relative position outside Cluster"));
                            }
                            self.entered = true;
                        }
                        ParseStep::Event(ElementEvent::Leaf { header, data }) => {
                            if !self.entered {
                                return Err(Refusal::Cue("cue target is not Cluster"));
                            }
                            match header.id {
                                // A repeated Timestamp is passed over (RFC 8794 §12).
                                TIMESTAMP if self.cluster_time.is_none() => {
                                    self.cluster_time = Some(ebml::uint(&data)?);
                                }
                                BLOCK_GROUP | SIMPLE_BLOCK => {
                                    let ticks = self
                                        .cluster_time
                                        .ok_or(Error::Invalid("Block before Cluster Timestamp"))?;
                                    self.blocks =
                                        self.blocks.checked_add(1).ok_or(Error::Overflow)?;
                                    let replay =
                                        reader.block_replay_location(header, self.cluster_time)?;
                                    let location = (header.id == BLOCK_GROUP).then(|| {
                                        crate::packet::block_group::GroupLocation {
                                            source: reader.request().source,
                                            segment_data: self.segment_data,
                                            header: header.start,
                                            data: header.data,
                                        }
                                    });
                                    let job = PacketBatchJob::new(
                                        data,
                                        header.id == SIMPLE_BLOCK,
                                        location,
                                        ticks,
                                        self.scale,
                                        self.configuration.clone(),
                                        self.limits,
                                        &self.pool,
                                    )?;
                                    self.phase = Phase::Batch {
                                        job,
                                        location: replay,
                                        first: FirstPacket::Unread,
                                    };
                                }
                                _ => (),
                            }
                        }
                        ParseStep::Event(ElementEvent::Skipped(_)) => (),
                        ParseStep::Event(ElementEvent::End { .. }) => {
                            return Err(Refusal::Cue(
                                "cue does not reference a random-access block",
                            ));
                        }
                        ParseStep::Finished => {
                            return Err(Refusal::Cue("cue beyond packet data"));
                        }
                        other => return Ok(crate::step::pending(other)?),
                    }
                }
                Phase::Batch {
                    job,
                    location,
                    first,
                } => match Self::step_batch(
                    job,
                    &mut self.configuration,
                    &mut self.saw_state_change,
                    work,
                    cancel,
                )? {
                    ParseStep::Event(_) if !matches!(first, FirstPacket::Unread) => (),
                    ParseStep::Event(packet) => {
                        *first = FirstPacket::Other;
                        if packet.packet.track == self.track
                            && packet.packet.keyframe
                            && packet.packet.pts_ns == Some(self.wanted)
                        {
                            if self.relative.is_some_and(|p| p != location.block_offset())
                                || self.cue.block.is_some_and(|n| n != self.blocks)
                            {
                                // Equal-time RAPs can precede the explicitly
                                // referenced Block. Keep validating complete
                                // batches until its actual address is reached.
                                // A passed address or conflicting selectors
                                // cannot be repaired into another source RAP.
                                let position = location.block_offset();
                                let passed = self.relative.is_some_and(|p| p < position)
                                    || self.cue.block.is_some_and(|n| n < self.blocks);
                                let conflict = self.relative == Some(position)
                                    && self.cue.block.is_some_and(|n| n != self.blocks)
                                    || self.cue.block == Some(self.blocks)
                                        && self.relative.is_some_and(|p| p != position);
                                if passed || conflict {
                                    return Err(Refusal::Cue(
                                        "cue position disagrees with referenced block",
                                    ));
                                }
                                continue;
                            }
                            // From the first physical Cluster there is no
                            // earlier per-track state history. This forward
                            // validation has already processed every preceding
                            // group and the complete target batch. Prove the
                            // Cue's state here so whole-first-Cluster replay can
                            // start with all tracks' initial configuration
                            // without repeating the same input range.
                            if self.cue.cluster == self.anchor.offset() {
                                let state = match packet.configuration.codec_state(self.track) {
                                    None => 0,
                                    Some(state) => {
                                        state
                                            .position()
                                            .required("unlocated validated CodecState")?
                                            .segment_position
                                    }
                                };
                                if state != self.cue.codec_state {
                                    return Err(Refusal::Cue(
                                        "cue CodecState does not match referenced block",
                                    ));
                                }
                            }
                            *first = FirstPacket::Landing;
                        }
                    }
                    ParseStep::Finished => {
                        self.phase = if matches!(first, FirstPacket::Landing) {
                            Phase::Replay(location.clone())
                        } else {
                            Phase::Envelope
                        };
                    }
                    other => return Ok(crate::step::pending(other)?),
                },
                Phase::Replay(location) => {
                    if !work.try_charge(1) {
                        return Ok(ParseStep::Yield);
                    }
                    let cluster_time = if self.whole_cluster {
                        reader.begin_internal_cluster_range(
                            location.checkpoint(),
                            location.cluster_offset(),
                        )?;
                        None
                    } else {
                        reader.restore_internal_block(location)?;
                        location.cluster_time
                    };
                    self.phase = Phase::Done(ValidatedCue {
                        actual_ns: self.wanted,
                        scanned_bytes: self.limits.scan_bytes - self.remaining,
                        location: location.clone(),
                        replay_cluster_time: cluster_time,
                        unchanged_state_prefix: !self.saw_state_change,
                    });
                }
                Phase::Done(cue) => return Ok(ParseStep::Event(cue.clone())),
            }
        }
    }
}

crate::storage::usage::storage!(CueValidationJob, |s| [
    s.configuration,
    match &s.phase {
        Phase::Batch { job, .. } => Some(job),
        _ => None,
    }
]);

#[cfg(test)]
mod tests;
