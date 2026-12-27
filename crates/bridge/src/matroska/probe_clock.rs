//! The demux clock of a track's first packets, read from a bounded probe prefix.
use super::{MatroskaFeedPacket, audio_clock::AudioBinding};
use crate::timeline::{MatroskaPacketTiming, PacketClock, ProbeTimeline, Timeline};
use triergon_core::{Budget, BudgetVec, Error, Result};
use triergon_matroska::TypedPacket as Packet;

const MAX_PREFIX_PACKETS: usize = 4096;

/// Retain scalar timing rows for the caller's selected packets of one feed
/// during discovery. The feed's `push` observes a packet.
#[derive(Debug)]
pub struct MatroskaClockProbe<'feed> {
    binding: AudioBinding<'feed>,
    maximum_packets: usize,
    rows: BudgetVec<PacketClock>,
    timeline: ProbeTimeline,
}

impl<'feed> MatroskaClockProbe<'feed> {
    pub(super) fn new(
        binding: AudioBinding<'feed>,
        budget: &Budget,
        maximum_packets: usize,
    ) -> Result<Self> {
        super::check_limit(maximum_packets, MAX_PREFIX_PACKETS)?;
        Ok(Self {
            binding,
            maximum_packets,
            rows: BudgetVec::new(budget),
            timeline: ProbeTimeline::default(),
        })
    }

    /// Observe one framed packet and return its ordinal in this prefix.
    /// Allocation pressure leaves the ordinal and clock unchanged.
    pub fn push(&mut self, packet: &MatroskaFeedPacket<'_>) -> Result<usize> {
        self.push_timing(|binding| binding.timing(packet))
    }

    /// Project the original Dolby packet without requiring decoder admission.
    pub fn push_source(&mut self, packet: &Packet) -> Result<usize> {
        self.push_timing(|binding| binding.source_timing(packet))
    }

    fn push_timing(
        &mut self,
        project: impl FnOnce(AudioBinding<'_>) -> Result<MatroskaPacketTiming>,
    ) -> Result<usize> {
        let ordinal = self.rows.len();
        super::check_limit(
            ordinal.checked_add(1).ok_or(Error::Overflow)?,
            self.maximum_packets,
        )?;
        let timing = project(self.binding)?;
        let mut next = self.timeline;
        let row = next.push(ordinal, timing)?;
        self.rows.try_push(row).map_err(|failure| failure.error)?;
        self.timeline = next;
        Ok(ordinal)
    }

    /// Freeze the observed prefix before delivering any of its clock rows.
    pub fn finish(self) -> MatroskaClockPrefix<'feed> {
        MatroskaClockPrefix(self)
    }
}

/// Replays the probe's timestamp projection without retaining packet payloads.
#[derive(Debug)]
pub struct MatroskaClockPrefix<'feed>(MatroskaClockProbe<'feed>);

impl<'feed> MatroskaClockPrefix<'feed> {
    /// The clock of the packet the probe numbered `ordinal`. Fails with
    /// `Invalid` for an ordinal it did not give.
    pub fn timing(&self, ordinal: usize) -> Result<MatroskaPacketTiming> {
        let row = self
            .0
            .rows
            .as_slice()
            .get(ordinal)
            .ok_or(Error::Invalid(self.0.binding.missing_ordinal()))?;
        self.0.timeline.resolve(ordinal, *row)
    }

    /// Continue the same clock after the caller replays the prefix.
    pub fn into_live(self) -> MatroskaClock<'feed> {
        MatroskaClock {
            binding: self.0.binding,
            timeline: self.0.timeline.into_live(),
        }
    }
}

/// Forward clock for one feed binding. Rebuild it on a new seek generation.
/// The feed's `observe` advances it by one packet.
#[derive(Debug)]
pub struct MatroskaClock<'feed> {
    binding: AudioBinding<'feed>,
    timeline: Timeline,
}

impl MatroskaClock<'_> {
    /// The clock of the next framed packet.
    pub fn observe(&mut self, packet: &MatroskaFeedPacket<'_>) -> Result<MatroskaPacketTiming> {
        self.advance(|binding| binding.timing(packet))
    }

    /// Advance the original Dolby clock without requiring decoder admission.
    pub fn observe_source(&mut self, packet: &Packet) -> Result<MatroskaPacketTiming> {
        self.advance(|binding| binding.source_timing(packet))
    }

    fn advance(
        &mut self,
        project: impl FnOnce(AudioBinding<'_>) -> Result<MatroskaPacketTiming>,
    ) -> Result<MatroskaPacketTiming> {
        let timing = project(self.binding)?;
        let mut next = self.timeline;
        let row = next.push(timing)?;
        let result = next.resolve(row)?;
        self.timeline = next;
        Ok(result)
    }
}

pub(super) fn syncframe_duration_ns(samples: u16, sample_rate: u32, scale_ns: u64) -> Option<u64> {
    let span_ns = (u64::from(samples) * 1_000_000_000).checked_div(u64::from(sample_rate))?;
    // Flooring twice gives the same whole tick count without multiplying
    // the sample rate by an arbitrary container scale.
    let ticks = span_ns.checked_div(scale_ns)?;
    (ticks != 0).then_some(ticks * scale_ns)
}
