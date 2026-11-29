//! The demux clock of a track's first packets, read from a bounded probe prefix.
use super::{MatroskaFeedPacket, audio_clock::AudioBinding};
use triergon_core::{Budget, BudgetVec, Error, Result};
use triergon_matroska::TypedPacket as Packet;

const MAX_PREFIX_PACKETS: usize = 4096;

/// One packet's demux clock in nanoseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MatroskaPacketTiming {
    /// The presentation time in nanoseconds, when the packet has one.
    pub pts_ns: Option<i64>,
    /// The decode time in nanoseconds, when the packet has one.
    pub dts_ns: Option<i64>,
    /// The duration in nanoseconds, when the block or track states one.
    pub duration_ns: Option<u64>,
}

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

impl MatroskaPacketTiming {
    pub(crate) fn demux(packet: &Packet) -> Result<Self> {
        let timing = triergon_matroska::compat::clock::packet_timing(packet.packet.timing)?;
        Ok(Self {
            pts_ns: timing
                .pts
                .map(triergon_matroska::timing::ExactTime::rounded_ns)
                .transpose()?,
            dts_ns: None,
            duration_ns: timing
                .duration
                .map(triergon_matroska::timing::ExactTime::rounded_duration_ns)
                .transpose()?,
        })
    }
}

#[derive(Clone, Copy, Debug)]
enum Stamp {
    Relative(i128),
    Absolute(i128),
}

impl Stamp {
    fn offset(self, delta: i128) -> Result<Self> {
        Ok(match self {
            Self::Relative(value) => {
                Self::Relative(value.checked_add(delta).ok_or(Error::Overflow)?)
            }
            Self::Absolute(value) => {
                Self::Absolute(value.checked_add(delta).ok_or(Error::Overflow)?)
            }
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PacketClock {
    stamp: Option<Stamp>,
    duration_ns: Option<u64>,
}

impl PacketClock {
    fn resolve(self, shift: Option<i128>) -> Result<MatroskaPacketTiming> {
        let pts = match self.stamp {
            None => None,
            Some(Stamp::Absolute(value)) => Some(value),
            Some(Stamp::Relative(value)) => Some(
                value
                    .checked_add(shift.unwrap_or(0))
                    .ok_or(Error::Overflow)?,
            ),
        }
        .map(i64::try_from)
        .transpose()
        .map_err(|_| Error::Overflow)?;
        Ok(MatroskaPacketTiming {
            pts_ns: pts,
            dts_ns: pts,
            duration_ns: self.duration_ns,
        })
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Timeline {
    next: i128,
    /// First absolute clock minus the relative elapsed time at that packet.
    shift: Option<i128>,
}

impl Timeline {
    pub(crate) fn push(&mut self, timing: MatroskaPacketTiming) -> Result<PacketClock> {
        let stamp = if let Some(pts) = timing.pts_ns {
            let pts = i128::from(pts);
            if self.shift.is_none() {
                self.shift = Some(pts.checked_sub(self.next).ok_or(Error::Overflow)?);
            }
            self.next = pts;
            Some(Stamp::Absolute(pts))
        } else if timing.duration_ns.is_some() {
            Some(if self.shift.is_some() {
                Stamp::Absolute(self.next)
            } else {
                Stamp::Relative(self.next)
            })
        } else {
            None
        };
        if let Some(duration) = timing.duration_ns {
            self.next = self
                .next
                .checked_add(i128::from(duration))
                .ok_or(Error::Overflow)?;
        }
        Ok(PacketClock {
            stamp,
            duration_ns: timing.duration_ns,
        })
    }

    pub(crate) fn resolve(self, clock: PacketClock) -> Result<MatroskaPacketTiming> {
        clock.resolve(self.shift)
    }
}

#[derive(Clone, Copy, Debug)]
struct InitialDuration {
    packets: usize,
    first: Stamp,
    duration_ns: u64,
}

impl InitialDuration {
    fn offset(self, index: usize) -> Result<i128> {
        i128::from(self.duration_ns)
            .checked_mul(index as i128)
            .ok_or(Error::Overflow)
    }

    fn clock(self, index: usize) -> Result<PacketClock> {
        Ok(PacketClock {
            stamp: Some(self.first.offset(self.offset(index)?)?),
            duration_ns: Some(self.duration_ns),
        })
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ProbeTimeline {
    timeline: Timeline,
    leading: usize,
    untimed: usize,
    seen_duration: bool,
    fill: Option<InitialDuration>,
}

impl ProbeTimeline {
    pub(crate) fn push(
        &mut self,
        count: usize,
        timing: MatroskaPacketTiming,
    ) -> Result<PacketClock> {
        if !self.seen_duration {
            if let Some(duration_ns) = timing.duration_ns {
                self.seen_duration = true;
                // A single prefix interval captures backfill. Once a duration
                // reaches the stream, that interval cannot be extended later.
                if self.leading != 0 {
                    let mut fill = InitialDuration {
                        packets: self.leading,
                        first: Stamp::Relative(0),
                        duration_ns,
                    };
                    if let Some(anchor) = self.timeline.shift {
                        fill.first = Stamp::Absolute(
                            anchor
                                .checked_sub(fill.offset(self.untimed)?)
                                .ok_or(Error::Overflow)?,
                        );
                        // Backdating an existing anchor stops at the packet
                        // that supplied it. An anchor at the head stays
                        // eligible for duration fill.
                        if self.untimed != 0 {
                            fill.packets = self.untimed;
                        }
                    }
                    if fill.packets == count {
                        self.timeline.next = match fill.first.offset(fill.offset(count)?)? {
                            Stamp::Relative(value) | Stamp::Absolute(value) => value,
                        };
                    }
                    self.fill = Some(fill);
                }
            } else if self.leading == count
                && timing.pts_ns.is_none_or(|pts| {
                    self.timeline
                        .shift
                        .is_none_or(|anchor| anchor == i128::from(pts))
                })
            {
                self.leading += 1;
                if self.timeline.shift.is_none() && timing.pts_ns.is_none() {
                    self.untimed += 1;
                }
            }
        }
        self.timeline.push(timing)
    }

    pub(crate) fn resolve(
        self,
        index: usize,
        original: PacketClock,
    ) -> Result<MatroskaPacketTiming> {
        let clock = match self.fill.filter(|fill| index < fill.packets) {
            Some(fill) => fill.clock(index)?,
            None => original,
        };
        self.timeline.resolve(clock)
    }

    pub(crate) fn into_live(self) -> Timeline {
        self.timeline
    }
}

pub(super) fn syncframe_duration_ns(samples: u16, sample_rate: u32, scale_ns: u64) -> Option<u64> {
    let span_ns = (u64::from(samples) * 1_000_000_000).checked_div(u64::from(sample_rate))?;
    // Flooring twice gives the same whole tick count without multiplying
    // the sample rate by an arbitrary container scale.
    let ticks = span_ns.checked_div(scale_ns)?;
    (ticks != 0).then_some(ticks * scale_ns)
}
