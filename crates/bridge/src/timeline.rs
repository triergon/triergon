//! Matroska track identity and the demux packet timeline, which the feeds and
//! the subtitle receivers share. Nothing here reads a player output.
use triergon_core::{Error, Result};
use triergon_matroska::{Configuration, TypedPacket as Packet};

pub(crate) fn same_configuration(a: &Configuration, b: &Configuration) -> bool {
    a.generation() == b.generation()
        && a.revision() == b.revision()
        && std::ptr::eq(a.tracks(), b.tracks())
}

/// A track of one Matroska configuration, which its packets must match.
#[derive(Clone, Debug)]
pub(crate) struct Association {
    pub(crate) configuration: Configuration,
    pub(crate) track: usize,
}

impl Association {
    pub(crate) fn matches(&self, packet: &Packet) -> bool {
        self.track == packet.packet.track
            && same_configuration(&self.configuration, &packet.configuration)
    }
}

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
