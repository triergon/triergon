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
        BLOCK_GROUP, ClusterCheckpoint, ElementEvent, ElementHeader, ElementReader, SIMPLE_BLOCK,
        TIMESTAMP, replay::ReplayLocation,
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
        matched: bool,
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
    header: Option<ElementHeader>,
    relative: Option<u64>,
    cluster_time: Option<u64>,
    blocks: u64,
    first: bool,
    failed: bool,
    cue_refuted: bool,
    segment_data: Option<u64>,
    saw_state_change: bool,
}
/// A source Cue and the exact requested playback/replay target context.
#[derive(Debug)]
pub(crate) struct CueTarget {
    pub cue: Cue,
    pub track: usize,
    pub scale: NonZeroU64,
    pub anchor: ClusterCheckpoint,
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
            whole_cluster,
        } = target;
        if !configuration.belongs_to(pool) {
            return Err(Error::ForeignPool);
        }
        if configuration
            .tracks()
            .get(track)
            .is_none_or(|t| t.kind != crate::track::Track::VIDEO)
        {
            return Err(Error::Unsupported("seek requires video track"));
        }
        if configuration.tracks()[track].number != cue.track {
            return Err(Error::Invalid("cue/configuration track mismatch"));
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
            header: None,
            relative: None,
            cluster_time: None,
            blocks: 0,
            first: true,
            failed: false,
            cue_refuted: false,
            segment_data: None,
            saw_state_change: false,
        })
    }
    pub(crate) fn with_segment_data(mut self, segment_data: u64) -> Self {
        self.segment_data = Some(segment_data);
        self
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
            return Err(Error::Invalid(
                "cue validation requires replacement after error",
            ));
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
        let result = (|| {
            reader.healthy_for_job(work, cancel)?;
            self.advance(reader, work, cancel)
        })();
        match result {
            Err(Error::Backpressure(triergon_core::Backpressure {
                requested,
                available,
            })) => Ok(ParseStep::Backpressure {
                requested,
                available,
            }),
            Err(error) => {
                self.failed = true;
                // Until the Cluster's header is read, anything but a Cluster there
                // is the Cue's error.
                self.cue_refuted |= self.header.is_none()
                    && matches!(
                        error,
                        Error::Invalid(_)
                            | Error::Truncated
                            | Error::Overflow
                            | Error::Unsupported(_)
                            | Error::Limit { .. }
                    );
                Err(error)
            }
            other => other,
        }
    }
    fn advance(
        &mut self,
        reader: &mut ElementReader,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<ValidatedCue>> {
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
                        i128::from(self.configuration.tracks()[self.track].codec_delay_ns),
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
                                || self.header.is_some()
                            {
                                self.cue_refuted = true;
                                return Err(Error::Invalid(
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
                                self.cue_refuted = true;
                                return Err(Error::Invalid(
                                    "cue relative position outside Cluster",
                                ));
                            }
                            self.header = Some(header);
                        }
                        ParseStep::Event(ElementEvent::Leaf { header, data }) => {
                            if self.header.is_none() {
                                return Err(Error::Invalid("cue target is not Cluster"));
                            }
                            match header.id {
                                // A repeated Timestamp is passed over (RFC 8794 §12).
                                TIMESTAMP if self.cluster_time.is_none() => {
                                    self.cluster_time = Some(ebml::uint(&data)?);
                                }
                                BLOCK_GROUP | SIMPLE_BLOCK => {
                                    let ticks = self
                                        .cluster_time
                                        .required("Block before Cluster Timestamp")?;
                                    self.blocks =
                                        self.blocks.checked_add(1).ok_or(Error::Overflow)?;
                                    let replay =
                                        reader.block_replay_location(header, self.cluster_time)?;
                                    self.first = true;
                                    let location = match (header.id, self.segment_data) {
                                        (BLOCK_GROUP, Some(segment_data)) => {
                                            Some(crate::packet::block_group::GroupLocation {
                                                source: reader.request().source,
                                                segment_data,
                                                header: header.start,
                                                data: header.data,
                                            })
                                        }
                                        _ => None,
                                    };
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
                                        matched: false,
                                    };
                                }
                                _ => (),
                            }
                        }
                        ParseStep::Event(ElementEvent::Skipped(_)) => (),
                        ParseStep::Event(ElementEvent::End { .. }) => {
                            self.cue_refuted = true;
                            return Err(Error::Invalid(
                                "cue does not reference a random-access block",
                            ));
                        }
                        ParseStep::Finished => {
                            self.cue_refuted = true;
                            return Err(Error::Invalid("cue beyond packet data"));
                        }
                        other => return crate::step::pending(other),
                    }
                }
                Phase::Batch {
                    job,
                    location,
                    matched,
                } => match Self::step_batch(
                    job,
                    &mut self.configuration,
                    &mut self.saw_state_change,
                    work,
                    cancel,
                )? {
                    ParseStep::Event(_) if *matched => (),
                    ParseStep::Event(packet) => {
                        if self.first
                            && packet.packet.track == self.track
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
                                    self.cue_refuted = true;
                                    return Err(Error::Invalid(
                                        "cue position disagrees with referenced block",
                                    ));
                                }
                                self.first = false;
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
                                    self.cue_refuted = true;
                                    return Err(Error::Invalid(
                                        "cue CodecState does not match referenced block",
                                    ));
                                }
                            }
                            *matched = true;
                        } else {
                            self.first = false;
                        }
                    }
                    ParseStep::Finished => {
                        self.phase = if *matched {
                            Phase::Replay(location.clone())
                        } else {
                            Phase::Envelope
                        };
                    }
                    other => return crate::step::pending(other),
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
